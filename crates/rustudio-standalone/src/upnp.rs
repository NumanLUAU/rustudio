//! Just enough UPnP to forward ports on a home router: find the gateway, add,
//! remove and read its public address. Only used when the hub owner turns it on.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// Seconds a mapping lasts if nobody renews it, so a hub that dies does not
/// leave the ports open for good.
pub const LEASE: u32 = 3600;
/// UPnP error from routers that only make mappings without an end.
const ONLY_PERMANENT: &str = "725";
const MAX_REPLY: u64 = 256 * 1024;
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

pub struct Gateway {
    control: String,
    service: String,
    /// This machine's address as the router sees it.
    local: Ipv4Addr,
}

/// The `LOCATION` header of a discovery reply.
fn location(reply: &str) -> Option<&str> {
    reply.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("location").then(|| value.trim())
    })
}

/// "http://host:port" of a URL.
fn origin(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    Some(&url[..7 + rest.find('/').unwrap_or(rest.len())])
}

/// A device may only point us at itself, on the local network: anything on the
/// network can answer a discovery.
fn trusted(url: &str, from: IpAddr) -> bool {
    let local = match from {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(_) => false,
    };
    let host = origin(url).map(|o| o[7..].split(':').next().unwrap_or_default());
    local && host.and_then(|h| h.parse::<IpAddr>().ok()) == Some(from)
}

/// The control URL and service type in a router's device description.
fn control_url(xml: &str, location: &str) -> Option<(String, String)> {
    let base = origin(location)?;
    SERVICES.iter().find_map(|service| {
        let block = xml.split("</service>").find(|b| b.contains(service))?;
        let path = tag(block, "controlURL")?;
        let url = if path.starts_with("http://") {
            // Never off the router that described itself.
            (origin(path)? == base).then(|| path.to_string())?
        } else {
            format!("{base}/{}", path.trim_start_matches('/'))
        };
        Some((url, service.to_string()))
    })
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let rest = xml.split_once(&format!("<{name}>"))?.1;
    Some(rest.split_once('<')?.0.trim())
}

fn envelope(service: &str, action: &str, args: &[(&str, String)]) -> String {
    let args: String = args.iter().map(|(n, v)| format!("<{n}>{v}</{n}>")).collect();
    format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{args}</u:{action}></s:Body></s:Envelope>"
    )
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .new_agent()
}

fn read(response: &mut ureq::http::Response<ureq::Body>) -> Result<String, String> {
    let mut text = String::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_REPLY)
        .read_to_string(&mut text)
        .map_err(|e| format!("router: {e}"))?;
    Ok(text)
}

/// Asks the local network for an internet gateway.
pub fn discover() -> Result<Gateway, String> {
    const NONE: &str = "no router answered. UPnP may be off in the router's settings";
    let fail = |e: std::io::Error| format!("router search: {e}");
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(fail)?;
    socket.set_read_timeout(Some(Duration::from_millis(500))).map_err(fail)?;
    for version in [1, 2] {
        let search = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\n\
             ST: urn:schemas-upnp-org:device:InternetGatewayDevice:{version}\r\n\r\n"
        );
        socket.send_to(search.as_bytes(), "239.255.255.250:1900").map_err(fail)?;
    }
    let until = Instant::now() + Duration::from_secs(3);
    let mut buffer = [0; 2048];
    while Instant::now() < until {
        let Ok((length, from)) = socket.recv_from(&mut buffer) else { continue };
        let reply = String::from_utf8_lossy(&buffer[..length]);
        let Some(url) = location(&reply).filter(|u| trusted(u, from.ip())) else { continue };
        let Ok(mut response) = agent().get(url).call() else { continue };
        let Ok(xml) = read(&mut response) else { continue };
        let Some((control, service)) = control_url(&xml, url) else { continue };
        let local = local_towards(from).ok_or(NONE)?;
        return Ok(Gateway { control, service, local });
    }
    Err(NONE.into())
}

fn local_towards(to: SocketAddr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(to).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

impl Gateway {
    /// The reply body, or the router's UPnP error code.
    fn call(&self, action: &str, args: &[(&str, String)]) -> Result<String, String> {
        let mut response = agent()
            .post(&self.control)
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPAction", &format!("\"{}#{action}\"", self.service))
            .send(&envelope(&self.service, action, args))
            .map_err(|e| format!("router: {e}"))?;
        let status = response.status();
        let body = read(&mut response)?;
        if status.is_success() {
            return Ok(body);
        }
        Err(tag(&body, "errorCode").map_or_else(|| format!("HTTP {}", status.as_u16()), str::to_string))
    }

    fn add(&self, port: u16, protocol: &str, lease: u32) -> Result<(), String> {
        self.call(
            "AddPortMapping",
            &[
                ("NewRemoteHost", String::new()),
                ("NewExternalPort", port.to_string()),
                ("NewProtocol", protocol.into()),
                ("NewInternalPort", port.to_string()),
                ("NewInternalClient", self.local.to_string()),
                ("NewEnabled", "1".into()),
                ("NewPortMappingDescription", "rustudio hub".into()),
                ("NewLeaseDuration", lease.to_string()),
            ],
        )
        .map(drop)
    }

    /// Forwards one port to this machine, or renews it.
    pub fn map(&self, port: u16, protocol: &str) -> Result<(), String> {
        match self.add(port, protocol, LEASE) {
            Err(e) if e == ONLY_PERMANENT => self.add(port, protocol, 0),
            other => other,
        }
        .map_err(|e| format!("the router refused {protocol} port {port} (error {e})"))
    }

    pub fn unmap(&self, port: u16, protocol: &str) {
        let args = [
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", protocol.into()),
        ];
        let _ = self.call("DeletePortMapping", &args);
    }

    pub fn external_ip(&self) -> Option<Ipv4Addr> {
        let body = self.call("GetExternalIPAddress", &[]).ok()?;
        tag(&body, "NewExternalIPAddress")?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn discovery_replies_are_read_and_checked() {
        let reply = "HTTP/1.1 200 OK\r\nST: x\r\nLocation: http://192.168.1.1:5000/desc.xml\r\n\r\n";
        let url = location(reply).unwrap();
        assert_eq!(url, "http://192.168.1.1:5000/desc.xml");
        let router: IpAddr = "192.168.1.1".parse().unwrap();
        assert!(trusted(url, router));
        assert!(!trusted(url, "192.168.1.2".parse().unwrap()), "points at another machine");
        assert!(!trusted("http://8.8.8.8/x", "8.8.8.8".parse().unwrap()), "not local");
        assert!(!trusted("http://router.example/x", router));
    }

    #[test]
    fn the_control_url_stays_on_the_router() {
        let xml = |path: &str| {
            format!(
                "<service><serviceType>urn:x:Layer3</serviceType><controlURL>/a</controlURL></service>\
                 <service><serviceType>{}</serviceType><controlURL>{path}</controlURL></service>",
                SERVICES[1]
            )
        };
        let at = "http://192.168.1.1:5000/desc.xml";
        let (url, service) = control_url(&xml("ctl/IPConn"), at).unwrap();
        assert_eq!((url.as_str(), service.as_str()), ("http://192.168.1.1:5000/ctl/IPConn", SERVICES[1]));
        assert!(control_url(&xml("http://10.0.0.9/ctl"), at).is_none());
        assert!(control_url("<service></service>", at).is_none());
    }

    /// A stand-in router on loopback: refuses a mapping with an end, then
    /// takes one without.
    #[test]
    fn routers_that_only_keep_permanent_mappings_get_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control = format!("http://{}/ctl", listener.local_addr().unwrap());
        let router = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let replies = [
                ("500 Internal Server Error", "<errorCode>725</errorCode>"),
                ("200 OK", ""),
            ];
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                let mut buffer = [0; 4096];
                while !request.contains("</s:Envelope>") {
                    let n = stream.read(&mut buffer).unwrap();
                    assert!(n > 0);
                    request.push_str(&String::from_utf8_lossy(&buffer[..n]));
                }
                let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).unwrap();
                seen.push(request);
            }
            seen
        });
        let gateway = Gateway { control, service: SERVICES[1].into(), local: Ipv4Addr::LOCALHOST };
        gateway.map(5000, "UDP").unwrap();
        let seen = router.join().unwrap();
        assert!(seen[0].contains("<NewLeaseDuration>3600<") && seen[1].contains("<NewLeaseDuration>0<"));
        assert!(seen[1].contains("<NewInternalClient>127.0.0.1<") && seen[1].contains("#AddPortMapping"));
    }
}
