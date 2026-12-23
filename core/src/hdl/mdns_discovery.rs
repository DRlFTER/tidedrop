use std::collections::{HashMap, HashSet};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::{interval_at, Instant};
use tokio_util::sync::CancellationToken;
use ts_rs::TS;

use crate::utils::{is_not_self_ip, parse_mdns_endpoint_info};
use crate::DeviceType;

#[derive(Debug, Clone, Default, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct EndpointInfo {
    pub fullname: String,
    pub id: String,
    pub name: Option<String>,
    pub ip: Option<String>,
    pub port: Option<String>,
    pub rtype: Option<DeviceType>,
    pub present: Option<bool>,
    /// The device scanned the QR code we're showing
    pub scanned: Option<bool>,
}

/// How often the search asks the network afresh
const ASK_AGAIN: Duration = Duration::from_secs(15);

pub struct MDnsDiscovery {
    daemon: ServiceDaemon,
    sender: broadcast::Sender<EndpointInfo>,
}

impl MDnsDiscovery {
    pub fn new(sender: broadcast::Sender<EndpointInfo>) -> Result<Self, anyhow::Error> {
        let daemon = ServiceDaemon::new()?;
        crate::utils::skip_unusable_interfaces(&daemon);

        Ok(Self { daemon, sender })
    }

    pub async fn run(self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("MDnsDiscovery: service starting");

        let service_type = "_FC9F5ED42C8A._tcp.local.";
        let mut receiver = self.daemon.browse(service_type)?;
        // The library asks ever more rarely, so a lost announcement could hide
        // a device for minutes: start the question over now and then
        let mut again = interval_at(Instant::now() + ASK_AGAIN, ASK_AGAIN);

        // Map with fullname as key and EndpointInfo as value
        let mut cache: HashMap<String, EndpointInfo> = HashMap::new();
        // Devices already logged as out of reach
        let mut unreachable: HashSet<String> = HashSet::new();

        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("MDnsDiscovery: tracker cancelled, breaking");
                    break;
                }
                _ = again.tick() => {
                    if self.daemon.stop_browse(service_type).is_ok() {
                        // Hear it stop first, or the library logs an error
                        while let Ok(event) = receiver.recv_async().await {
                            if matches!(event, ServiceEvent::SearchStopped(_)) {
                                break;
                            }
                        }
                    }
                    receiver = self.daemon.browse(service_type)?;
                }
                r = receiver.recv_async() => {
                    match r {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            let fullname = info.get_fullname().to_string();
                            let port = info.get_port();

                            // Our own announcement comes back to us
                            let addresses: Vec<_> = info
                                .get_addresses_v4()
                                .into_iter()
                                .filter(|ip| is_not_self_ip(ip))
                                .copied()
                                .collect();
                            if addresses.is_empty() {
                                continue;
                            }

                            // Decode the "n" text properties
                            let Some(n) = info.get_property("n") else { continue };
                            let Ok(found) = parse_mdns_endpoint_info(n.val_str()) else {
                                continue;
                            };
                            let scanned = found.qr_data.as_deref().and_then(crate::qr::matches);
                            // A hidden device has a name only for who showed it the code
                            let Some(name) = found
                                .name
                                .or_else(|| scanned.as_ref().and_then(|s| s.name.clone()))
                            else {
                                continue;
                            };

                            // A device may list several addresses; not all need work
                            let mut reached = None;
                            for ip in &addresses {
                                let ip_port = format!("{ip}:{port}");
                                let connect = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    TcpStream::connect(&ip_port),
                                )
                                .await;
                                if matches!(connect, Ok(Ok(_))) {
                                    reached = Some((*ip, ip_port));
                                    break;
                                }
                            }
                            let Some((ip, ip_port)) = reached else {
                                if unreachable.insert(fullname) {
                                    info!("MDnsDiscovery: found {name} at {addresses:?} port {port}, but can't connect to it");
                                }
                                continue;
                            };
                            unreachable.remove(&fullname);

                            let ei = EndpointInfo {
                                fullname: fullname.clone(),
                                id: ip_port,
                                name: Some(name),
                                ip: Some(ip.to_string()),
                                port: Some(port.to_string()),
                                rtype: Some(found.device_type),
                                present: Some(true),
                                scanned: Some(scanned.is_some()),
                            };
                            if cache.insert(fullname, ei.clone()).is_none() {
                                info!("ServiceResolved: Resolved a new service: {:?}", ei);
                            }
                            let _ = self.sender.send(ei);
                        }
                        Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                            if let Some(ei) = cache.remove(&fullname) {
                                info!("ServiceRemoved: Remove a previous service: {}", fullname);
                                let _ = self.sender.send(EndpointInfo {
                                    id: ei.id,
                                    ..Default::default()
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            error!("MDnsDiscovery: error: {}", err);
                            break;
                        }
                    }
                }
            }
        }

        // Each search makes its own daemon thread, so stop it again
        let _ = self.daemon.stop_browse(service_type);
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }

        Ok(())
    }
}
