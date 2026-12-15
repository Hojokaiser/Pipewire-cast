//! Finds Cast devices and groups with mDNS (`_googlecast._tcp`).

use std::net::{IpAddr, SocketAddr};
use std::sync::mpsc::Sender;

use mdns_sd::{ServiceDaemon, ServiceEvent};

const SERVICE: &str = "_googlecast._tcp.local.";

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// the device's own id (TXT `id`), stable across restarts and address changes
    pub id: String,
    /// the name people gave it (TXT `fn`)
    pub name: String,
    /// model (TXT `md`), "Google Cast Group" for groups
    pub model: String,
    /// where its Cast control port is; groups use another port on their leader speaker
    pub addr: SocketAddr,
}

pub enum Event {
    Found(Device),
    Lost(String),
}

/// Browses in the background and reports devices by id. Keep the returned daemon alive.
pub fn browse(tx: Sender<Event>) -> Result<ServiceDaemon, String> {
    let d = ServiceDaemon::new().map_err(|e| format!("network search isn't possible: {e}"))?;
    let rx = d.browse(SERVICE).map_err(|e| format!("network search isn't possible: {e}"))?;
    std::thread::Builder::new()
        .name("mdns".into())
        .spawn(move || {
            // mDNS reports removals by full service name; remember which device each name was
            let mut names = std::collections::HashMap::<String, String>::new();
            while let Ok(ev) = rx.recv() {
                match ev {
                    ServiceEvent::ServiceResolved(i) => {
                        let txt = |k: &str| i.get_property_val_str(k).map(str::to_string).filter(|s| !s.is_empty());
                        let Some(id) = txt("id") else { continue };
                        let ip = i.get_addresses_v4().into_iter().next().map(|a| IpAddr::V4(*a)).or_else(|| i.get_addresses().iter().next().copied());
                        // a link-local IPv6 address alone is useless without its interface; the IPv4 one follows shortly
                        let Some(ip) = ip.filter(|ip| !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())) else { continue };
                        let name = txt("fn").unwrap_or_else(|| i.get_fullname().split("._").next().unwrap_or("Cast device").to_string());
                        names.insert(i.get_fullname().to_string(), id.clone());
                        let dev = Device { id, name, model: txt("md").unwrap_or_default(), addr: SocketAddr::new(ip, i.get_port()) };
                        if tx.send(Event::Found(dev)).is_err() { break; }
                    }
                    ServiceEvent::ServiceRemoved(_, full) => {
                        if let Some(id) = names.remove(&full) {
                            if tx.send(Event::Lost(id)).is_err() { break; }
                        }
                    }
                    ServiceEvent::SearchStopped(_) => break,
                    _ => {}
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(d)
}
