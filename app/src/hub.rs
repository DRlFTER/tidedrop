//! Everything the windows show, in one place. Any change sends them a fresh
//! snapshot; they only draw it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rqs_lib::channel::{
    ChannelAction, ChannelDirection, ChannelMessage, TransferMetadata, TransferType,
};
use rqs_lib::{
    DeviceType, EndpointInfo, OutboundPayload, SendInfo, State, TextPayloadType, Visibility, RQS,
};
use tokio::runtime::Handle;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{mpsc, watch};

use crate::clipboard::{self, Received};
use crate::firewall;
use crate::system;

#[path = "demo.rs"]
mod demo;

/// How often progress is pushed to the windows
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const TEMPORARY: Duration = Duration::from_secs(10 * 60);
/// Our own network goes this long after it starts or a phone joins, if nothing is sent
const NETWORK_UNUSED: Duration = Duration::from_secs(5 * 60);
/// ... and this long after the last send to a phone on it ends
const NETWORK_AFTER_SEND: Duration = Duration::from_secs(2 * 60);
/// ... or this long when this PC left its Wi-Fi (and the internet) for it
const NETWORK_AFTER_FAST_SEND: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq)]
pub enum Status {
    Asking,
    Connecting,
    Waiting,
    Active,
    Done,
    Declined,
    Cancelled,
    Failed,
}

impl Status {
    pub fn is_over(self) -> bool {
        matches!(
            self,
            Status::Done | Status::Declined | Status::Cancelled | Status::Failed
        )
    }
}

#[derive(Clone)]
pub struct Device {
    /// "ip:port"
    pub id: String,
    pub name: String,
    pub kind: &'static str,
}

#[derive(Clone)]
pub struct TextCard {
    /// "link", "text" or "wifi"
    pub kind: &'static str,
    pub preview: String,
}

#[derive(Clone)]
pub struct Transfer {
    pub id: String,
    pub incoming: bool,
    /// For outgoing transfers, which device in the list
    pub device_id: Option<String>,
    pub peer: String,
    pub kind: &'static str,
    pub status: Status,
    pub files: Vec<String>,
    pub paths: Vec<String>,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub pin: Option<String>,
    pub description: Option<String>,
    pub text: Option<TextCard>,
    /// Pausing this PC's Wi-Fi would make this incoming transfer much faster
    pub wifi_pause: Option<rqs_lib::channel::WifiPause>,
    /// At least one of the incoming items is a folder
    pub has_folder: bool,
    /// What was received is on the clipboard, ready to paste
    pub copied: bool,
}

#[derive(Clone)]
pub struct FileItem {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub folder: bool,
}

/// This PC's own Wi-Fi network, for a phone that shares no network with it
#[derive(Clone, PartialEq)]
pub struct OwnNetwork {
    pub ssid: String,
    pub password: String,
    /// Up and joinable; false while it is still starting
    pub ready: bool,
    /// Addresses of devices on it start with this, e.g. "192.168.137."
    pub prefix: String,
    /// The Wi-Fi network this PC left so ours runs at full speed
    pub paused_from: Option<String>,
    /// The 2.4 GHz network this PC could leave to make ours much faster
    pub can_pause: Option<String>,
}

#[derive(Clone)]
pub struct Snapshot {
    pub device_name: String,
    pub default_name: String,
    /// Phones connect over Bluetooth and the transfer uses our own Wi-Fi network
    pub direct: bool,
    /// What arrives goes on the clipboard; `None` until the user has been asked
    pub copy_received: Option<bool>,
    /// The folder picked for received files; `None` for Downloads
    pub save_folder: Option<PathBuf>,
    /// What this PC lacks for the direct link; the switch is off and greyed out
    pub direct_blocked: Option<&'static str>,
    /// This PC has Wi-Fi Direct, so it can host its own network
    pub can_host: bool,
    /// This PC has the Bluetooth that makes a phone show up while we search
    pub can_wake: bool,
    /// Windows Firewall would turn phones away
    pub firewall_blocked: bool,
    pub visibility: &'static str,
    /// Unix milliseconds when "for 10 minutes" runs out
    pub visible_until: Option<u64>,
    pub devices: Vec<Device>,
    pub transfers: Vec<Transfer>,
    pub staged: Vec<FileItem>,
    pub notice: Option<String>,
    pub own_network: Option<OwnNetwork>,
    /// The link to show as a QR code, for a phone to scan
    pub qr_link: Option<String>,
}

struct Model {
    view: Snapshot,
    /// What the Copy button copies, kept out of the snapshot (Wi-Fi passwords)
    secrets: HashMap<String, String>,
    searching: bool,
    /// When our own network turns itself off, unless a send is running
    network_until: Option<Instant>,
    next_id: u32,
    /// Which "phone joined" watcher is the current one
    join_watcher: u64,
    pushed: Instant,
}

/// How the hub reaches the windows. Both run on a background thread, so they
/// hand over to the UI thread themselves.
pub struct Notifier {
    pub snapshot: Box<dyn Fn(Snapshot) + Send + Sync>,
    pub visibility: Box<dyn Fn(Visibility) + Send + Sync>,
}

pub struct Hub {
    notifier: Notifier,
    runtime: Handle,
    model: Mutex<Model>,
    rqs: Mutex<RQS>,
    core: broadcast::Sender<ChannelMessage>,
    sender: mpsc::Sender<SendInfo>,
    visibility: Arc<Mutex<watch::Sender<Visibility>>>,
    /// Holding this keeps our own network up
    network: Mutex<Option<rqs_lib::own_network::Hotspot>>,
}

pub fn visibility_name(v: Visibility) -> &'static str {
    match v {
        Visibility::Visible => "everyone",
        Visibility::Temporarily => "temporary",
        Visibility::Invisible => "hidden",
    }
}

fn kind_name(kind: Option<&DeviceType>) -> &'static str {
    match kind {
        Some(DeviceType::Phone) => "phone",
        Some(DeviceType::Tablet) => "tablet",
        Some(DeviceType::Laptop) => "laptop",
        _ => "unknown",
    }
}

impl Hub {
    pub fn new(
        notifier: Notifier,
        runtime: Handle,
        rqs: RQS,
        sender: mpsc::Sender<SendInfo>,
    ) -> Self {
        let visibility = rqs.visibility_sender.clone();
        let current = *visibility.lock().unwrap().borrow();
        Self {
            notifier,
            runtime,
            core: rqs.message_sender.clone(),
            model: Mutex::new(Model {
                view: Snapshot {
                    device_name: rqs_lib::device_name(),
                    default_name: rqs_lib::default_device_name(),
                    direct: system::saved_direct(),
                    copy_received: system::saved_copy_received(),
                    save_folder: system::saved_download_folder(),
                    direct_blocked: None,
                    can_host: true,
                    can_wake: true,
                    firewall_blocked: false,
                    visibility: visibility_name(current),
                    visible_until: None,
                    devices: Vec::new(),
                    transfers: Vec::new(),
                    staged: Vec::new(),
                    notice: None,
                    own_network: None,
                    qr_link: None,
                },
                secrets: HashMap::new(),
                searching: false,
                network_until: None,
                next_id: 0,
                join_watcher: 0,
                pushed: Instant::now(),
            }),
            rqs: Mutex::new(rqs),
            sender,
            visibility,
            network: Mutex::new(None),
        }
    }

    fn model(&self) -> MutexGuard<'_, Model> {
        // A panic elsewhere must not take the whole app with it
        self.model.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.model().view.clone()
    }

    /// Send the windows the latest state, and open or close the popup to match.
    fn publish(&self) {
        let view = {
            let mut model = self.model();
            model.pushed = Instant::now();
            model.view.clone()
        };
        (self.notifier.snapshot)(view);
    }

    /// Follow the protocol core: transfer events and visibility changes.
    pub fn listen(self: &Arc<Self>, mut events: broadcast::Receiver<ChannelMessage>) {
        let hub = self.clone();
        self.runtime.spawn(async move {
            loop {
                match events.recv().await {
                    Ok(message) => hub.apply(message),
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });

        let hub = self.clone();
        let mut changes = self.visibility.lock().unwrap().subscribe();
        self.runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                let now = *changes.borrow_and_update();
                {
                    let mut model = hub.model();
                    model.view.visibility = visibility_name(now);
                    model.view.visible_until = (now == Visibility::Temporarily).then(|| {
                        (SystemTime::now() + TEMPORARY)
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis() as u64)
                    });
                }
                (hub.notifier.visibility)(now);
                hub.publish();
            }
        });
    }

    fn apply(self: &Arc<Self>, message: ChannelMessage) {
        if message.direction != ChannelDirection::LibToFront {
            return;
        }
        let Some(state) = message.state else { return };
        let meta = message.meta.unwrap_or_default();
        let id = message.id;

        let mut received = None;
        let progress_only = {
            let mut model = self.model();

            if state == State::WaitingForUserConsent
                && message.rtype == Some(TransferType::Inbound)
            {
                model.view.transfers.retain(|t| t.id != id);
                model.view.transfers.push(incoming(id, &meta));
                false
            } else {
                let Some(index) = model.view.transfers.iter().position(|t| t.id == id) else {
                    return;
                };
                if model.view.transfers[index].status.is_over() {
                    return;
                }

                // We declined, so there is nothing left to show
                if state == State::Rejected && model.view.transfers[index].incoming {
                    model.view.transfers.remove(index);
                    false
                } else {
                    let before = model.view.transfers[index].status;
                    let secret = update(&mut model.view.transfers[index], state, &meta);
                    let after = model.view.transfers[index].status;
                    // A send just ended: a little longer, in case there's another
                    if !model.view.transfers[index].incoming && after.is_over() && before != after
                    {
                        // Sooner while the PC is off its own Wi-Fi for it
                        let paused = model
                            .view
                            .own_network
                            .as_ref()
                            .is_some_and(|n| n.paused_from.is_some());
                        let wait = if paused {
                            NETWORK_AFTER_FAST_SEND
                        } else {
                            NETWORK_AFTER_SEND
                        };
                        model.network_until = Some(Instant::now() + wait);
                    }
                    // Just arrived: it goes on the clipboard, if the user wants that
                    let copy = model.view.copy_received == Some(true);
                    let t = &model.view.transfers[index];
                    if copy && t.incoming && after == Status::Done && before != after {
                        received = match &secret {
                            Some(text) => Some(Received::Text {
                                text: text.clone(),
                                private: t.text.as_ref().is_some_and(|c| c.kind == "wifi"),
                            }),
                            None => (!t.paths.is_empty()).then(|| Received::Files(t.paths.clone())),
                        }
                        .map(|what| (id.clone(), what));
                    }
                    if let Some(secret) = secret {
                        model.secrets.insert(id, secret);
                    }
                    before == after
                        && after == Status::Active
                        && model.pushed.elapsed() < PROGRESS_EVERY
                }
            }
        };

        if !progress_only {
            self.release_network_if_idle();
            self.publish();
        }
        if let Some((id, what)) = received {
            self.put_on_clipboard(id, what);
        }
    }

    /// Off the event loop: a photo has to be decoded first, and another app
    /// may be holding the clipboard.
    fn put_on_clipboard(self: &Arc<Self>, id: String, what: Received) {
        let hub = self.clone();
        self.runtime.spawn_blocking(move || {
            if let Err(e) = clipboard::put(&what) {
                log::warn!("Couldn't copy what was received: {e:#}");
                return;
            }
            for t in hub.model().view.transfers.iter_mut() {
                // Only the latest one is still on it
                t.copied = t.id == id;
            }
            hub.publish();
        });
    }

    /// Put up this PC's own Wi-Fi network for a phone that isn't on the same
    /// Wi-Fi. Once the phone joins it, it shows up in the device list.
    pub fn start_own_network(self: &Arc<Self>) {
        {
            let mut model = self.model();
            if model.view.own_network.is_some() || !model.view.can_host {
                return;
            }
            model.view.notice = None;
            model.network_until = Some(Instant::now() + NETWORK_UNUSED);
            model.view.own_network = Some(OwnNetwork {
                ssid: String::new(),
                password: String::new(),
                ready: false,
                prefix: String::new(),
                paused_from: None,
                can_pause: None,
            });
        }
        self.publish();

        let hub = self.clone();
        let mut joined = rqs_lib::own_network::joined();
        joined.mark_unchanged();
        self.runtime.spawn(async move {
            // A 2.4 GHz connection holds our network to its channel (~9.5 MB/s);
            // leaving it lets ours run at full speed (47 MB/s measured)
            let can_pause = tokio::task::spawn_blocking(rqs_lib::wifi::current)
                .await
                .ok()
                .flatten()
                .filter(|w| w.worth_pausing())
                .map(|w| w.name);
            match rqs_lib::own_network::host(None).await {
                Ok(hotspot) => {
                    if hub.network_up(hotspot, can_pause) {
                        // Look again, now on the new network too
                        hub.restart_search();
                        hub.search_when_phones_join(joined);
                        hub.turn_off_network_when_unused();
                    }
                }
                Err(e) => {
                    log::error!("Couldn't start our own network: {e:#}");
                    let mut model = hub.model();
                    model.view.own_network = None;
                    model.view.notice = Some(
                        "Couldn't start this PC's Wi-Fi network. Check that Wi-Fi is on."
                            .to_owned(),
                    );
                }
            }
            hub.publish();
        });
    }

    /// Our network is up: show it and keep it. False if it was turned off
    /// again while it was starting.
    fn network_up(&self, hotspot: rqs_lib::own_network::Hotspot, can_pause: Option<String>) -> bool {
        let paused_from = hotspot.paused_from().map(str::to_owned);
        let info = OwnNetwork {
            ssid: hotspot.ssid().to_owned(),
            password: hotspot.password().to_owned(),
            ready: true,
            prefix: {
                let [a, b, c, _] = hotspot.gateway().octets();
                format!("{a}.{b}.{c}.")
            },
            can_pause: if paused_from.is_some() { None } else { can_pause },
            paused_from,
        };
        {
            let mut model = self.model();
            if model.view.own_network.is_none() {
                return false;
            }
            model.view.own_network = Some(info);
        }
        *self.network.lock().unwrap_or_else(|e| e.into_inner()) = Some(hotspot);
        true
    }

    /// Leave this PC's 2.4 GHz Wi-Fi and restart our network on the freed
    /// radio, so sends to a phone on it run at full speed. The PC has no
    /// internet until our network turns off.
    pub fn own_network_faster(self: &Arc<Self>) {
        let can_pause = {
            let mut model = self.model();
            let sending = model
                .view
                .transfers
                .iter()
                .any(|t| !t.incoming && !t.status.is_over());
            let Some(network) = model.view.own_network.as_mut() else { return };
            // A restart mid-send would cut it off
            if !network.ready || network.paused_from.is_some() || sending {
                return;
            }
            let Some(name) = network.can_pause.clone() else { return };
            network.ready = false;
            model.view.notice = None;
            name
        };
        self.publish();

        let hub = self.clone();
        self.runtime.spawn(async move {
            let paused = match rqs_lib::wifi::pause().await {
                Ok(paused) => paused,
                Err(e) => {
                    log::error!("Couldn't pause Wi-Fi: {e:#}");
                    {
                        let mut model = hub.model();
                        if let Some(network) = model.view.own_network.as_mut() {
                            network.ready = true;
                            network.can_pause = None;
                        }
                        model.view.notice =
                            Some(format!("Couldn't leave {can_pause}, so the speed stays as it was."));
                    }
                    hub.publish();
                    return;
                }
            };
            // Let go of the old network, so it can be restarted on the free radio
            hub.network.lock().unwrap_or_else(|e| e.into_inner()).take();
            match rqs_lib::own_network::host(Some(paused)).await {
                Ok(hotspot) => {
                    if hub.network_up(hotspot, Some(can_pause)) {
                        // Devices seen over the Wi-Fi we just left are out of reach
                        {
                            let mut model = hub.model();
                            let prefix = model
                                .view
                                .own_network
                                .as_ref()
                                .map(|n| n.prefix.clone())
                                .unwrap_or_default();
                            model.view.devices.retain(|d| d.id.starts_with(&prefix));
                        }
                        hub.restart_search();
                    }
                }
                Err(e) => {
                    log::error!("Couldn't restart our own network: {e:#}");
                    let mut model = hub.model();
                    model.view.own_network = None;
                    model.view.notice = Some(
                        "Couldn't restart this PC's Wi-Fi network. Check that Wi-Fi is on."
                            .to_owned(),
                    );
                }
            }
            hub.publish();
        });
    }

    pub fn stop_own_network(&self) {
        {
            let mut model = self.model();
            // Phones on it can't be reached once it's gone
            if let Some(network) = model.view.own_network.take() {
                if !network.prefix.is_empty() {
                    model.view.devices.retain(|d| !d.id.starts_with(&network.prefix));
                }
            }
        }
        self.network.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.publish();
    }

    /// Show the code a phone scans to appear here without Bluetooth.
    pub fn show_qr(&self) {
        let started = rqs_lib::qr::start();
        {
            let mut model = self.model();
            match started {
                Ok(link) => model.view.qr_link = Some(link),
                Err(e) => {
                    log::error!("Couldn't make a QR code: {e:#}");
                    model.view.notice = Some("Couldn't make a QR code.".to_owned());
                }
            }
        }
        self.publish();
    }

    /// The code goes, but a phone that already scanned it stays known.
    pub fn hide_qr(&self) {
        self.model().view.qr_link = None;
        self.publish();
    }

    /// The window is closed and nothing is being sent: the network can go.
    fn release_network_if_idle(&self) {
        let idle = {
            let mut model = self.model();
            let sending = model
                .view
                .transfers
                .iter()
                .any(|t| !t.incoming && !t.status.is_over());
            let idle = !model.searching && !sending && model.view.own_network.is_some();
            if idle {
                model.view.own_network = None;
            }
            idle
        };
        if idle {
            self.network.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    /// A search started before a phone joined our network never hears it,
    /// so start afresh each time one joins, once it has had time to settle.
    fn search_when_phones_join(self: &Arc<Self>, mut joined: watch::Receiver<u64>) {
        // One watcher at a time: an older one, left from a network turned off
        // earlier, stops at the next join
        let me = {
            let mut model = self.model();
            model.join_watcher += 1;
            model.join_watcher
        };
        let hub = self.clone();
        self.runtime.spawn(async move {
            while joined.changed().await.is_ok() {
                if hub.model().join_watcher != me {
                    return;
                }
                // The phone has just arrived: give it time to be used
                hub.model().network_until = Some(Instant::now() + NETWORK_UNUSED);
                for wait in [2, 6] {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    if hub.model().view.own_network.is_none() {
                        return;
                    }
                    log::info!("A phone joined our network; searching again");
                    hub.restart_search();
                }
            }
        });
    }

    /// Our network shouldn't keep a phone off its usual Wi-Fi for nothing:
    /// it goes when nobody joins or sends for a while, but never mid-send.
    fn turn_off_network_when_unused(self: &Arc<Self>) {
        let hub = self.clone();
        self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let expired = {
                    let model = hub.model();
                    if model.view.own_network.is_none() {
                        return;
                    }
                    let sending = model
                        .view
                        .transfers
                        .iter()
                        .any(|t| !t.incoming && !t.status.is_over());
                    !sending && model.network_until.is_some_and(|until| Instant::now() >= until)
                };
                if expired {
                    log::info!("Our own network went unused; turning it off");
                    hub.stop_own_network();
                    return;
                }
            }
        });
    }

    fn restart_search(self: &Arc<Self>) {
        let searching = std::mem::replace(&mut self.model().searching, false);
        if searching {
            self.rqs.lock().unwrap().stop_discovery();
            self.start_search();
        }
    }

    fn command(&self, id: &str, action: ChannelAction) {
        let _ = self.core.send(ChannelMessage {
            id: id.to_owned(),
            direction: ChannelDirection::FrontToLib,
            action: Some(action),
            ..Default::default()
        });
    }

    pub fn respond(&self, id: &str, accept: bool) {
        self.answer(
            id,
            if accept {
                ChannelAction::AcceptTransfer
            } else {
                ChannelAction::RejectTransfer
            },
        );
    }

    /// Accept, pausing this PC's Wi-Fi until the transfer is over.
    pub fn respond_fast(&self, id: &str) {
        self.answer(id, ChannelAction::AcceptTransferFast);
    }

    fn answer(&self, id: &str, action: ChannelAction) {
        let accept = action != ChannelAction::RejectTransfer;
        {
            let mut model = self.model();
            let Some(t) = model.view.transfers.iter_mut().find(|t| t.id == id) else {
                return;
            };
            // The first answer wins; accepting twice would restart the files
            if t.status != Status::Asking {
                return;
            }
            t.status = Status::Active;
        }
        self.command(id, action);
        if !accept {
            self.dismiss(id);
        } else {
            self.publish();
        }
    }

    pub fn cancel(&self, id: &str) {
        self.command(id, ChannelAction::CancelTransfer);
    }

    pub fn dismiss(&self, id: &str) {
        {
            let mut model = self.model();
            model.view.transfers.retain(|t| t.id != id);
            model.secrets.remove(id);
        }
        self.publish();
    }

    /// Ctrl+C: the files waiting for a device, as if copied in Explorer.
    pub fn copy_staged(self: &Arc<Self>) {
        let paths: Vec<String> = self.model().view.staged.iter().map(|f| f.path.clone()).collect();
        if !paths.is_empty() {
            // No card has what's on the clipboard now
            self.put_on_clipboard(String::new(), Received::Files(paths));
        }
    }

    /// The card's Copy button.
    pub fn copy_text(&self, id: &str) {
        let what = {
            let model = self.model();
            let private = model
                .view
                .transfers
                .iter()
                .any(|t| t.id == id && t.text.as_ref().is_some_and(|c| c.kind == "wifi"));
            model.secrets.get(id).map(|text| Received::Text {
                text: text.clone(),
                private,
            })
        };
        if let Some(Err(e)) = what.map(|w| clipboard::put(&w)) {
            log::warn!("Couldn't copy to the clipboard: {e:#}");
        }
        self.dismiss(id);
    }

    pub fn secret(&self, id: &str) -> Option<String> {
        self.model().secrets.get(id).cloned()
    }

    /// The answer to the first-time question, and the switch in Settings.
    pub fn set_copy_received(&self, on: bool) {
        system::save_copy_received(on);
        self.model().view.copy_received = Some(on);
        self.publish();
    }

    /// Where received files go from now on; `None` for Downloads.
    pub fn set_download_folder(&self, folder: Option<PathBuf>) {
        {
            let rqs = self.rqs.lock().unwrap_or_else(|e| e.into_inner());
            // Picking Downloads itself is the same as picking nothing
            rqs.set_download_path(None);
            let folder = folder.filter(|f| *f != rqs_lib::get_download_dir());
            rqs.set_download_path(folder.clone());
            system::save_download_folder(folder.as_deref());
            self.model().view.save_folder = folder;
        }
        self.publish();
    }

    pub fn set_visibility(&self, visibility: Visibility) {
        system::save_visibility(visibility);
        self.visibility
            .lock()
            .unwrap()
            .send_modify(|v| *v = visibility);
    }

    /// Keep off what this PC's radios can't do. The user's direct link choice
    /// stays saved, and applies again once the hardware is there.
    pub async fn check_radios(&self) {
        let (blocked, can_host, can_wake) = tokio::task::spawn_blocking(|| {
            (
                rqs_lib::radio::direct_link_blocker(),
                rqs_lib::radio::has_wifi_direct(),
                rqs_lib::radio::can_wake_phones(),
            )
        })
        .await
        .unwrap_or((None, true, true));
        let on = blocked.is_none() && system::saved_direct();
        // The adapter may claim more than Windows will do
        let can_wake = can_wake && !*rqs_lib::radio::wake_beacon_failed().borrow();
        {
            let mut model = self.model();
            if model.view.direct == on
                && model.view.direct_blocked == blocked
                && model.view.can_host == can_host
                && model.view.can_wake == can_wake
            {
                return;
            }
            model.view.direct = on;
            model.view.direct_blocked = blocked;
            model.view.can_host = can_host;
            model.view.can_wake = can_wake;
        }
        if let Some(why) = blocked {
            log::info!("Direct link turned off: {why}");
        }
        self.rqs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_direct_only(on);
        self.publish();
    }

    /// Show or clear the firewall warning; true while it shows.
    async fn check_firewall(&self) -> bool {
        let blocked = tokio::task::spawn_blocking(firewall::blocked)
            .await
            .unwrap_or(false);
        let changed = {
            let mut model = self.model();
            std::mem::replace(&mut model.view.firewall_blocked, blocked) != blocked
        };
        if changed {
            self.publish();
        }
        blocked
    }

    /// Windows asks the user before anything changes.
    pub fn allow_firewall(self: &Arc<Self>) {
        let hub = self.clone();
        self.runtime.spawn(async move {
            let done = tokio::task::spawn_blocking(firewall::allow).await;
            if !matches!(done, Ok(Ok(_))) {
                log::warn!("Couldn't allow Tidedrop through the firewall: {done:?}");
                hub.model().view.notice =
                    Some("Couldn't change Windows Firewall.".to_owned());
                hub.publish();
            }
            hub.check_firewall().await;
        });
    }

    pub fn set_direct(&self, on: bool) {
        if self.model().view.direct_blocked.is_some() {
            return;
        }
        {
            let rqs = self.rqs.lock().unwrap_or_else(|e| e.into_inner());
            rqs.set_direct_only(on);
        }
        system::save_direct(on);
        self.model().view.direct = on;
        self.publish();
    }

    /// An empty name goes back to the computer's own.
    pub fn rename(&self, name: &str) {
        {
            let rqs = self.rqs.lock().unwrap_or_else(|e| e.into_inner());
            rqs.set_device_name(Some(name));
        }
        // Save what the core kept after tidying it up
        let now = rqs_lib::device_name();
        let custom = (now != rqs_lib::default_device_name()).then_some(now.as_str());
        system::save_device_name(custom);
        self.model().view.device_name = now;
        self.publish();
    }

    /// Queue files to be sent to whichever device is picked next.
    pub fn add_files(&self, paths: &[String]) {
        // Reading a big folder takes a moment, so before the state is locked
        let found: Vec<_> = paths.iter().map(|p| file_item(p)).collect();
        {
            let mut model = self.model();
            model.view.notice = None;
            for item in found {
                match item {
                    Ok(item) => {
                        if !model.view.staged.iter().any(|f| f.path == item.path) {
                            model.view.staged.push(item);
                        }
                    }
                    Err(why) => model.view.notice = Some(why),
                }
            }
        }
        self.publish();
    }

    pub fn clear_files(&self) {
        {
            let mut model = self.model();
            model.view.staged.clear();
            model.view.notice = None;
        }
        self.publish();
    }

    /// Send `paths`, or the queued files if none are given, to a nearby device.
    pub fn send(&self, device_id: &str, paths: Option<Vec<String>>) -> Result<(), String> {
        let mut problem = None;
        let given: Option<Vec<FileItem>> = paths.map(|paths| {
            paths
                .iter()
                .filter_map(|p| file_item(p).map_err(|why| problem = Some(why)).ok())
                .collect()
        });
        let info = {
            let mut model = self.model();
            let device = model
                .view
                .devices
                .iter()
                .find(|d| d.id == device_id)
                .cloned()
                .ok_or("That device is no longer nearby")?;

            let files = given.unwrap_or_else(|| model.view.staged.clone());
            if files.is_empty() {
                model.view.notice = problem;
                drop(model);
                self.publish();
                return Ok(());
            }
            let busy = model.view.transfers.iter().any(|t| {
                !t.incoming && t.device_id.as_deref() == Some(device_id) && !t.status.is_over()
            });
            if busy {
                return Ok(());
            }

            model.next_id += 1;
            let id = format!("out-{}", model.next_id);
            // Something left out of the send is still worth saying
            model.view.notice = problem;
            model
                .view
                .transfers
                .retain(|t| t.incoming || t.device_id.as_deref() != Some(device_id));
            model.view.transfers.push(Transfer {
                id: id.clone(),
                incoming: false,
                device_id: Some(device.id.clone()),
                peer: device.name.clone(),
                kind: device.kind,
                status: Status::Connecting,
                files: files.iter().map(|f| f.name.clone()).collect(),
                paths: Vec::new(),
                total_bytes: files.iter().map(|f| f.size).sum(),
                done_bytes: 0,
                pin: None,
                description: None,
                text: None,
                wifi_pause: None,
                has_folder: false,
                copied: false,
            });

            SendInfo {
                id,
                name: device.name,
                addr: device.id,
                ob: OutboundPayload::Files(files.into_iter().map(|f| f.path).collect()),
            }
        };

        self.sender.try_send(info).map_err(|e| e.to_string())?;
        self.publish();
        Ok(())
    }

    /// Look for devices, and wake nearby phones, while the main window is open.
    pub fn start_search(self: &Arc<Self>) {
        let hub = self.clone();
        // discovery() spawns tasks, so it needs to run on the async runtime
        self.runtime.spawn(async move {
            hub.check_radios().await;
            let watcher = hub.clone();
            tokio::spawn(async move {
                // Windows may be asking about this right now; notice the answer
                while watcher.check_firewall().await && watcher.model().searching {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            });
            let (found, mut devices) = broadcast::channel::<EndpointInfo>(32);
            {
                let mut model = hub.model();
                if model.searching {
                    return;
                }
                model.searching = true;
            }
            let started = hub.rqs.lock().unwrap().discovery(found);
            if let Err(e) = started {
                log::error!("Couldn't search for devices: {e}");
                hub.model().searching = false;
                return;
            }

            // Whether Windows really sends the beacon shows only now
            let mut wake_failed = rqs_lib::radio::wake_beacon_failed();
            loop {
                tokio::select! {
                    found = devices.recv() => match found {
                        Ok(found) => hub.device_changed(found),
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    },
                    Ok(()) = wake_failed.changed() => {
                        let failed = *wake_failed.borrow_and_update();
                        hub.model().view.can_wake = !failed;
                        hub.publish();
                    }
                }
            }
        });
    }

    fn device_changed(&self, found: EndpointInfo) {
        // Scanned the code we're showing: that's the one to send to
        let mut send_to = None;
        {
            let mut model = self.model();
            if !model.searching {
                return;
            }
            if found.scanned == Some(true) && model.view.qr_link.take().is_some() {
                log::info!("A device scanned our QR code");
                if !model.view.staged.is_empty() {
                    send_to = Some(found.id.clone());
                }
            }
            let devices = &mut model.view.devices;
            match found.name {
                Some(name) => {
                    // A restarted device comes back on a new port
                    devices.retain(|d| d.id != found.id && d.name != name);
                    devices.push(Device {
                        id: found.id,
                        name,
                        kind: kind_name(found.rtype.as_ref()),
                    });
                }
                None => devices.retain(|d| d.id != found.id),
            }
        }
        self.publish();
        if let Some(Err(e)) = send_to.map(|id| self.send(&id, None)) {
            log::warn!("Couldn't send after the QR code was scanned: {e}");
        }
    }

    /// The main window closed: stop searching and forget what it was showing.
    pub fn main_closed(&self) {
        self.rqs.lock().unwrap().stop_discovery();
        {
            let mut model = self.model();
            model.searching = false;
            model.view.devices.clear();
            model.view.staged.clear();
            model.view.notice = None;
            model.view.qr_link = None;
            // A send still connecting has to prove it made the code
            if !model.view.transfers.iter().any(|t| !t.incoming && !t.status.is_over()) {
                rqs_lib::qr::stop();
            }
            model
                .view
                .transfers
                .retain(|t| t.incoming || !t.status.is_over());
        }
        self.release_network_if_idle();
        self.publish();
    }

    /// Tell phones we're gone, but never hang on the way out.
    pub fn shutdown(&self) {
        let mut rqs = self.rqs.lock().unwrap_or_else(|e| e.into_inner());
        self.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(3), rqs.stop()).await;
        });
    }
}

/// A file or folder ready to send, or what to tell the user about it
fn file_item(path: &str) -> Result<FileItem, String> {
    let name = Path::new(path)
        .file_name()
        .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned());
    let fail = |e: std::io::Error| format!("Couldn't add {name}: {e}");

    let folder = std::fs::metadata(path).map_err(fail)?.is_dir();
    let files = rqs_lib::files_to_send(Path::new(path)).map_err(fail)?;
    if files.is_empty() {
        return Err(format!("{name} is an empty folder."));
    }
    let size = files
        .iter()
        .map(|(file, _)| std::fs::metadata(file).map_or(0, |m| m.len()))
        .sum();
    Ok(FileItem {
        path: path.to_owned(),
        name,
        size,
        folder,
    })
}

/// What arrived, as the files and folders now in the download folder: a
/// received folder is one item, not each file inside it. Also says whether
/// there is a folder among them.
fn received_items(paths: &[String], root: &str) -> (Vec<String>, bool) {
    let mut items: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut has_folder = false;
    for path in paths {
        let path = Path::new(path);
        let item = match path.strip_prefix(root) {
            Ok(inside) => {
                let mut parts = inside.components();
                let first = parts.next().map(|p| Path::new(root).join(p));
                has_folder |= parts.next().is_some();
                first.unwrap_or_else(|| path.to_path_buf())
            }
            Err(_) => path.to_path_buf(),
        };
        if seen.insert(item.clone()) {
            items.push(item);
        }
    }
    let items = items
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    (items, has_folder)
}

fn incoming(id: String, meta: &TransferMetadata) -> Transfer {
    let mut files = meta.files.clone().unwrap_or_default();
    let (paths, has_folder) = received_items(
        meta.paths.as_deref().unwrap_or_default(),
        meta.destination.as_deref().unwrap_or_default(),
    );
    if has_folder {
        files = paths
            .iter()
            .filter_map(|p| Some(Path::new(p).file_name()?.to_string_lossy().into_owned()))
            .collect();
    }
    Transfer {
        id,
        incoming: true,
        device_id: None,
        peer: meta
            .source
            .as_ref()
            .map_or_else(|| "A nearby device".to_owned(), |s| s.name.clone()),
        kind: kind_name(meta.source.as_ref().map(|s| &s.device_type)),
        status: Status::Asking,
        files,
        paths,
        total_bytes: meta.total_bytes,
        done_bytes: 0,
        pin: meta.pin_code.clone(),
        description: meta.text_description.clone(),
        text: None,
        wifi_pause: meta.wifi_pause.clone(),
        has_folder,
        copied: false,
    }
}

/// Apply a state change. Returns what the Copy button should copy, if anything.
fn update(t: &mut Transfer, state: State, meta: &TransferMetadata) -> Option<String> {
    if meta.pin_code.is_some() {
        t.pin = meta.pin_code.clone();
    }
    if meta.total_bytes > 0 {
        t.total_bytes = meta.total_bytes;
    }
    t.done_bytes = t.done_bytes.max(meta.ack_bytes);

    t.status = match state {
        State::SentUkeyClientInit if t.pin.is_some() => Status::Waiting,
        State::SentIntroduction => Status::Waiting,
        State::ReceivingFiles | State::SendingFiles => Status::Active,
        State::Finished => Status::Done,
        State::Rejected => Status::Declined,
        State::Cancelled => Status::Cancelled,
        State::Disconnected => Status::Failed,
        _ => t.status,
    };

    if t.status != Status::Done {
        return None;
    }
    t.done_bytes = t.total_bytes;
    let text = meta.text_payload.clone()?;

    let (kind, preview, copy) = if matches!(meta.text_type, Some(TextPayloadType::Wifi)) {
        // Arrives as "network: password"; the password stays off the screen
        let (network, password) = text.split_once(": ").unwrap_or(("", &text));
        ("wifi", network.to_owned(), password.to_owned())
    } else {
        let kind = if system::is_web_link(&text) {
            "link"
        } else {
            "text"
        };
        (kind, text.chars().take(500).collect(), text.clone())
    };
    t.text = Some(TextCard { kind, preview });
    Some(copy)
}
