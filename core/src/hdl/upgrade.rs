//! Moving a transfer that started over Bluetooth onto a Wi-Fi network of our
//! own, so it runs at Wi-Fi speed without either device needing a router.
//!
//! We host the network and offer it to the phone inside the encrypted
//! Bluetooth channel. The phone joins, connects to us, and the same keys carry
//! on over the new link. Message order follows Google's Nearby Connections
//! bandwidth upgrade (the receiving side hosts).

use anyhow::anyhow;
use prost::Message;

use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::{
    Medium, WifiDirectCredentials, WifiHotspotCredentials,
};
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
    ClientIntroductionAck, EventType, UpgradePathInfo,
};
use crate::location_nearby_connections::{
    offline_frame, v1_frame, BandwidthUpgradeNegotiationFrame, OfflineFrame, V1Frame,
};

fn negotiation(
    event: EventType,
    fill: impl FnOnce(&mut BandwidthUpgradeNegotiationFrame),
) -> OfflineFrame {
    let mut frame = BandwidthUpgradeNegotiationFrame {
        event_type: Some(event.into()),
        ..Default::default()
    };
    fill(&mut frame);
    OfflineFrame {
        version: Some(offline_frame::Version::V1.into()),
        v1: Some(V1Frame {
            r#type: Some(v1_frame::FrameType::BandwidthUpgradeNegotiation.into()),
            bandwidth_upgrade_negotiation: Some(frame),
            ..Default::default()
        }),
    }
}

/// "Join this Wi-Fi network and connect to me on `port`".
pub fn path_available(ssid: &str, password: &str, gateway: &str, port: u16) -> OfflineFrame {
    // QS_OFFER_MEDIUM=direct offers the same network as a Wi-Fi Direct group,
    // which phones accept even while they are on a Wi-Fi network (an experiment)
    if std::env::var("QS_OFFER_MEDIUM").is_ok_and(|v| v == "direct") {
        return negotiation(EventType::UpgradePathAvailable, |f| {
            f.upgrade_path_info = Some(UpgradePathInfo {
                medium: Some(Medium::WifiDirect.into()),
                wifi_direct_credentials: Some(WifiDirectCredentials {
                    ssid: Some(ssid.to_owned()),
                    password: Some(password.to_owned()),
                    port: Some(port.into()),
                    frequency: Some(-1),
                    gateway: Some(gateway.to_owned()),
                }),
                supports_disabling_encryption: Some(false),
                supports_client_introduction_ack: Some(true),
                ..Default::default()
            });
        });
    }
    negotiation(EventType::UpgradePathAvailable, |f| {
        f.upgrade_path_info = Some(UpgradePathInfo {
            medium: Some(Medium::WifiHotspot.into()),
            wifi_hotspot_credentials: Some(WifiHotspotCredentials {
                ssid: Some(ssid.to_owned()),
                password: Some(password.to_owned()),
                port: Some(port.into()),
                gateway: Some(gateway.to_owned()),
                frequency: Some(-1),
            }),
            supports_disabling_encryption: Some(false),
            supports_client_introduction_ack: Some(true),
            ..Default::default()
        });
    })
}

pub fn client_introduction_ack() -> OfflineFrame {
    negotiation(EventType::ClientIntroductionAck, |f| {
        f.client_introduction_ack = Some(ClientIntroductionAck {});
    })
}

pub fn safe_to_close() -> OfflineFrame {
    negotiation(EventType::SafeToClosePriorChannel, |_| {})
}

/// The plain "goodbye" that closes the old channel. The phone waits for it.
pub fn disconnection() -> OfflineFrame {
    OfflineFrame {
        version: Some(offline_frame::Version::V1.into()),
        v1: Some(V1Frame {
            r#type: Some(v1_frame::FrameType::Disconnection.into()),
            disconnection: Some(Default::default()),
            ..Default::default()
        }),
    }
}

/// What kind of negotiation message `bytes` holds, if it is one.
fn event_of(bytes: &[u8]) -> Option<EventType> {
    let frame = OfflineFrame::decode(bytes).ok()?;
    let v1 = frame.v1?;
    if v1.r#type() != v1_frame::FrameType::BandwidthUpgradeNegotiation {
        return None;
    }
    Some(v1.bandwidth_upgrade_negotiation?.event_type())
}

/// What the phone sends first on the new link. Returns the answer to send back.
fn answer_introduction(bytes: &[u8]) -> Result<Vec<u8>, anyhow::Error> {
    match event_of(bytes) {
        Some(EventType::ClientIntroduction) => Ok(client_introduction_ack().encode_to_vec()),
        other => Err(anyhow!("expected the phone's introduction, got {other:?}")),
    }
}

#[cfg(windows)]
pub use windows_impl::{begin, busy, host, joined, set_credentials, Hotspot, Upgrade};

#[cfg(windows)]
mod windows_impl {
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, Weak};
    use std::time::Duration;

    use anyhow::{anyhow, bail};
    use prost::Message;
    use rand::Rng;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use windows::core::HSTRING;
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementPublisher, WiFiDirectAdvertisementPublisherStatus,
        WiFiDirectConnectionListener, WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Security::Credentials::PasswordCredential;

    use super::{answer_introduction, path_available};
    use crate::location_nearby_connections::OfflineFrame;
    use crate::wifi::Paused;

    /// How long the phone has to join our network and connect
    /// (longer than the phone's own patience, so its verdict always comes first)
    const PHONE_JOINS_WITHIN: Duration = Duration::from_secs(60);
    /// How long the network stays up after a transfer lets go of it
    const LINGER: Duration = Duration::from_secs(20);
    /// ... when this PC's Wi-Fi is paused for it, which reconnects after
    const LINGER_PAUSED: Duration = Duration::from_secs(3);
    /// How long we wait for it after it says it is switching
    const SWITCH_WITHIN: Duration = Duration::from_secs(10);

    /// A Wi-Fi network hosted by this PC. It stays up while this exists, and
    /// the PC stays connected to its own Wi-Fi at the same time.
    /// A phone that has joined our network, registered with Windows. Google's
    /// own Windows code does this: without it Windows' WLAN service drops the
    /// phone about every two minutes, which would cut off a long transfer.
    #[derive(Debug)]
    struct Client(#[allow(dead_code)] WiFiDirectDevice);

    // Only held to keep the registration alive, never used from two threads
    unsafe impl Send for Client {}

    #[derive(Debug)]
    struct Network {
        publisher: WiFiDirectAdvertisementPublisher,
        _listener: WiFiDirectConnectionListener,
        _clients: Arc<Mutex<Vec<Client>>>,
        ssid: String,
        password: String,
        gateway: Ipv4Addr,
        /// Transfers holding the network right now (the linger doesn't count)
        users: AtomicUsize,
        stopped: AtomicBool,
        /// This PC's Wi-Fi, paused while this network runs. Declared last:
        /// dropped after the network has stopped, it reconnects.
        paused: Option<Paused>,
    }

    // The publisher is only ever started and stopped, from any thread
    unsafe impl Sync for Network {}

    impl Network {
        fn stop(&self) {
            if !self.stopped.swap(true, Ordering::Relaxed) {
                let _ = self.publisher.Stop();
                info!("Direct link: network {} stopped", self.ssid);
            }
        }
    }

    impl Drop for Network {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// One name and password for as long as we run, so a phone that has seen
    /// the network before can find and rejoin it. The app can fix them across
    /// restarts with [`set_credentials`].
    static CREDENTIALS: LazyLock<Mutex<(String, String)>> = LazyLock::new(|| {
        Mutex::new((
            format!("DIRECT-{}", rand::rng().random::<u32>()),
            format!("{:08x}", rand::rng().random::<u32>()),
        ))
    });

    /// Counts phones joining our network, so a search can look again
    static JOINED: LazyLock<tokio::sync::watch::Sender<u64>> =
        LazyLock::new(|| tokio::sync::watch::channel(0).0);

    /// Changes each time a phone joins our network.
    pub fn joined() -> tokio::sync::watch::Receiver<u64> {
        JOINED.subscribe()
    }

    /// Use this name and password the next time our network starts.
    pub fn set_credentials(ssid: &str, password: &str) {
        if let Ok(mut c) = CREDENTIALS.lock() {
            *c = (ssid.to_owned(), password.to_owned());
        }
    }

    /// The network in use right now, if any
    static CURRENT: tokio::sync::Mutex<Option<Weak<Network>>> = tokio::sync::Mutex::const_new(None);

    /// A transfer's hold on the network. When the last one lets go, the
    /// network stays up a little longer, so it doesn't vanish under a phone
    /// that is still cleaning up, and a quick retry finds it ready.
    #[derive(Debug)]
    pub struct Hotspot(Option<Arc<Network>>, Option<crate::utils::Hosting>);

    impl Hotspot {
        fn network(&self) -> &Network {
            self.0.as_ref().expect("held until dropped")
        }

        pub fn ssid(&self) -> &str {
            &self.network().ssid
        }

        pub fn password(&self) -> &str {
            &self.network().password
        }

        /// This PC's address on the network
        pub fn gateway(&self) -> Ipv4Addr {
            self.network().gateway
        }

        /// The Wi-Fi network this PC left so ours has the radio to itself
        pub fn paused_from(&self) -> Option<&str> {
            self.network().paused.as_ref().map(|p| p.network().name.as_str())
        }

        fn hold(network: Arc<Network>) -> Self {
            network.users.fetch_add(1, Ordering::Relaxed);
            Self(Some(network), None)
        }

        /// The network, started if need be. With `paused`, the PC's Wi-Fi has
        /// just been dropped: a network left over from before was started on
        /// the shared channel, so it is replaced unless a transfer uses it.
        async fn acquire(paused: Option<Paused>) -> Result<Self, anyhow::Error> {
            let mut current = CURRENT.lock().await;
            if let Some(network) = current.as_ref().and_then(Weak::upgrade) {
                let in_use = network.users.load(Ordering::Relaxed) > 0;
                if paused.is_none() || network.paused.is_some() || in_use {
                    if paused.is_some() {
                        // Dropping it reconnects the PC's Wi-Fi
                        info!("Direct link: network busy, not pausing Wi-Fi");
                    }
                    info!("Direct link: reusing network {}", network.ssid);
                    return Ok(Self::hold(network));
                }
                info!("Direct link: restarting the network on the freed radio");
                network.stop();
                // Let Windows take the old one down before the new one starts
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let network = Arc::new(Network::start(paused).await?);
            *current = Some(Arc::downgrade(&network));
            Ok(Self::hold(network))
        }
    }

    impl Drop for Hotspot {
        fn drop(&mut self) {
            let Some(network) = self.0.take() else { return };
            network.users.fetch_sub(1, Ordering::Relaxed);
            let linger = if network.paused.is_some() {
                LINGER_PAUSED
            } else {
                LINGER
            };
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    tokio::time::sleep(linger).await;
                    drop(network);
                });
            }
        }
    }

    /// A transfer is using our network right now.
    pub async fn busy() -> bool {
        CURRENT
            .lock()
            .await
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|n| n.users.load(Ordering::Relaxed) > 0)
    }

    fn local_addresses() -> HashSet<Ipv4Addr> {
        get_if_addrs::get_if_addrs()
            .map(|all| {
                all.into_iter()
                    .filter_map(|i| match i.ip() {
                        std::net::IpAddr::V4(ip) => Some(ip),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    impl Network {
        async fn start(paused: Option<Paused>) -> Result<Self, anyhow::Error> {
            let before = local_addresses();
            let (ssid, password) = CREDENTIALS
                .lock()
                .map_err(|_| anyhow!("credentials unavailable"))?
                .clone();

            let clients = Arc::new(Mutex::new(Vec::<Client>::new()));
            let listener = WiFiDirectConnectionListener::new()?;
            let held = clients.clone();
            listener.ConnectionRequested(&TypedEventHandler::<
                WiFiDirectConnectionListener,
                WiFiDirectConnectionRequestedEventArgs,
            >::new(move |_, args| {
                if let Some(args) = args.as_ref() {
                    let id = args.GetConnectionRequest()?.DeviceInformation()?.Id()?;
                    let held = held.clone();
                    std::thread::spawn(move || {
                        match WiFiDirectDevice::FromIdAsync(&id).and_then(|op| op.get()) {
                            Ok(device) => {
                                info!("Direct link: phone registered with Windows");
                                if let Ok(mut held) = held.lock() {
                                    held.push(Client(device));
                                }
                                JOINED.send_modify(|n| *n += 1);
                            }
                            Err(e) => info!("Direct link: couldn't register the phone: {e}"),
                        }
                    });
                }
                Ok(())
            }))?;

            let publisher = WiFiDirectAdvertisementPublisher::new()?;
            let advertisement = publisher.Advertisement()?;
            advertisement.SetIsAutonomousGroupOwnerEnabled(true)?;
            let legacy = advertisement.LegacySettings()?;
            legacy.SetIsEnabled(true)?;
            legacy.SetSsid(&HSTRING::from(ssid.as_str()))?;
            let credential = PasswordCredential::new()?;
            credential.SetPassword(&HSTRING::from(password.as_str()))?;
            legacy.SetPassphrase(&credential)?;
            publisher.Start()?;

            // Built before waiting, so that an early return still stops it
            let mut hotspot = Self {
                publisher,
                _listener: listener,
                _clients: clients,
                ssid,
                password,
                gateway: Ipv4Addr::UNSPECIFIED,
                users: AtomicUsize::new(0),
                stopped: AtomicBool::new(false),
                paused,
            };

            let mut started = false;
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                match hotspot.publisher.Status()? {
                    WiFiDirectAdvertisementPublisherStatus::Started => {
                        started = true;
                        break;
                    }
                    WiFiDirectAdvertisementPublisherStatus::Aborted => {
                        bail!("Windows refused to start the network")
                    }
                    _ => {}
                }
            }
            if !started {
                bail!("the network didn't start in time");
            }

            // Windows gives its side of the network an address a moment later
            for _ in 0..40 {
                let now = local_addresses();
                let new = now.difference(&before).find(|ip| !ip.is_link_local());
                let usual = now.iter().find(|ip| ip.octets()[..3] == [192, 168, 137]);
                if let Some(ip) = new.or(usual) {
                    hotspot.gateway = *ip;
                    return Ok(hotspot);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            bail!("the network has no address")
        }
    }

    /// An offer that has been sent to the phone and not yet taken up.
    #[derive(Debug)]
    pub struct Upgrade {
        hotspot: Hotspot,
        channel: oneshot::Receiver<TcpStream>,
    }

    impl Upgrade {
        /// The phone's connection on our network, once it has introduced itself.
        pub async fn channel(self) -> Result<(Hotspot, TcpStream), anyhow::Error> {
            let stream = tokio::time::timeout(SWITCH_WITHIN, self.channel)
                .await
                .map_err(|_| anyhow!("the phone never connected to our network"))?
                .map_err(|_| anyhow!("the phone's connection failed"))?;
            Ok((self.hotspot, stream))
        }
    }

    async fn read_frame(stream: &mut TcpStream) -> Result<Vec<u8>, anyhow::Error> {
        let length = stream.read_u32().await? as usize;
        if length > 64 * 1024 {
            bail!("unexpected frame size");
        }
        let mut frame = vec![0u8; length];
        stream.read_exact(&mut frame).await?;
        Ok(frame)
    }

    /// Wait for the phone on our network, and answer its introduction.
    async fn accept_phone(listener: TcpListener) -> Result<TcpStream, anyhow::Error> {
        let (mut stream, from) = tokio::time::timeout(PHONE_JOINS_WITHIN, listener.accept())
            .await
            .map_err(|_| anyhow!("the phone didn't join our network"))??;
        info!("Direct link: phone connected from {from}");
        stream.set_nodelay(true)?;

        let intro = read_frame(&mut stream).await?;
        let answer = answer_introduction(&intro)?;
        stream.write_u32(answer.len() as u32).await?;
        stream.write_all(&answer).await?;
        stream.flush().await?;
        Ok(stream)
    }

    /// Keep our network up while the result is held, so a phone can join it
    /// as ordinary Wi-Fi (for sending when there is no shared network).
    /// With `paused`, the PC has just left its Wi-Fi: a network still up
    /// from before is restarted on the freed radio, unless a transfer uses it.
    pub async fn host(paused: Option<Paused>) -> Result<Hotspot, anyhow::Error> {
        let mut hotspot = Hotspot::acquire(paused).await?;
        // A phone that joins it can only find us there
        hotspot.1 = Some(crate::utils::Hosting::new());
        info!(
            "Own network: {} up at {}{}",
            hotspot.ssid(),
            hotspot.gateway(),
            if hotspot.paused_from().is_some() {
                " (Wi-Fi paused, full speed)"
            } else {
                ""
            }
        );
        Ok(hotspot)
    }

    /// Start our network and build the offer for the phone. `paused` is the
    /// PC's Wi-Fi, already disconnected so the network gets the radio to itself.
    pub async fn begin(paused: Option<Paused>) -> Result<(Upgrade, OfflineFrame), anyhow::Error> {
        let hotspot = Hotspot::acquire(paused).await?;
        let network = hotspot.network();
        // Only on our network's side, so nothing else can connect to it
        let listener = TcpListener::bind((network.gateway, 0)).await?;
        let port = listener.local_addr()?.port();
        info!(
            "Direct link: network {} ready at {}:{port}",
            network.ssid, network.gateway
        );

        let offer = path_available(
            &network.ssid,
            &network.password,
            &network.gateway.to_string(),
            port,
        );
        let (sender, channel) = oneshot::channel();
        tokio::spawn(async move {
            match accept_phone(listener).await {
                Ok(stream) => {
                    let _ = sender.send(stream);
                }
                Err(e) => info!("Direct link: {e}"),
            }
        });

        Ok((Upgrade { hotspot, channel }, offer))
    }

    #[allow(dead_code)]
    fn _assert_decodable(bytes: &[u8]) -> Option<OfflineFrame> {
        OfflineFrame::decode(bytes).ok()
    }
}

#[cfg(not(windows))]
pub use other_impl::{begin, busy, host, joined, set_credentials, Hotspot, Upgrade};

#[cfg(not(windows))]
mod other_impl {
    use crate::location_nearby_connections::OfflineFrame;

    #[derive(Debug)]
    pub struct Hotspot;
    #[derive(Debug)]
    pub struct Upgrade;

    impl Upgrade {
        pub async fn channel(self) -> Result<(Hotspot, tokio::net::TcpStream), anyhow::Error> {
            Err(anyhow::anyhow!("not supported on this system"))
        }
    }

    impl Hotspot {
        pub fn ssid(&self) -> &str {
            ""
        }
        pub fn password(&self) -> &str {
            ""
        }
        pub fn gateway(&self) -> std::net::Ipv4Addr {
            std::net::Ipv4Addr::UNSPECIFIED
        }
        pub fn paused_from(&self) -> Option<&str> {
            None
        }
    }

    pub fn set_credentials(_ssid: &str, _password: &str) {}

    pub fn joined() -> tokio::sync::watch::Receiver<u64> {
        tokio::sync::watch::channel(0).1
    }

    pub async fn host(_paused: Option<crate::wifi::Paused>) -> Result<Hotspot, anyhow::Error> {
        Err(anyhow::anyhow!("not supported on this system"))
    }

    pub async fn begin(
        _paused: Option<crate::wifi::Paused>,
    ) -> Result<(Upgrade, OfflineFrame), anyhow::Error> {
        Err(anyhow::anyhow!("not supported on this system"))
    }

    pub async fn busy() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_carries_everything_the_phone_needs() {
        let frame = path_available("DIRECT-1", "abcd1234", "192.168.137.1", 4242);
        let back = OfflineFrame::decode(frame.encode_to_vec().as_slice()).unwrap();
        let negotiation = back.v1.unwrap().bandwidth_upgrade_negotiation.unwrap();
        assert_eq!(negotiation.event_type(), EventType::UpgradePathAvailable);
        let info = negotiation.upgrade_path_info.unwrap();
        assert_eq!(info.medium(), Medium::WifiHotspot);
        assert!(info.supports_client_introduction_ack());
        let creds = info.wifi_hotspot_credentials.unwrap();
        assert_eq!(creds.ssid(), "DIRECT-1");
        assert_eq!(creds.password(), "abcd1234");
        assert_eq!(creds.gateway(), "192.168.137.1");
        assert_eq!(creds.port(), 4242);
    }

    #[test]
    fn only_an_introduction_gets_answered() {
        let intro = negotiation(EventType::ClientIntroduction, |_| {}).encode_to_vec();
        let answer = answer_introduction(&intro).unwrap();
        assert_eq!(event_of(&answer), Some(EventType::ClientIntroductionAck));
        assert!(answer_introduction(&safe_to_close().encode_to_vec()).is_err());
        assert!(answer_introduction(b"junk").is_err());
    }
}
