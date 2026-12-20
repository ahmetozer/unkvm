// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! UPnP Internet Gateway Device: SSDP discovery, the device description, and the SOAP actions
//! that open, check and remove a port mapping. Plain HTTP/1.1 over a TCP stream, written here.
//!
//! Defences (the router is trusted only as far as it is the default gateway): an SSDP answer
//! counts only when it comes from the gateway's address and names a description on it; the
//! control URL must be on the gateway too; no redirects; replies are capped at 64 KiB; at most
//! three devices are looked at.

use super::net::Target;
use super::router::Proto;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::Instant;

const MAX_BODY: usize = 64 * 1024;
const MAX_DEVICES: usize = 3;
const SEARCH_TARGETS: [&str; 5] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];

/// A WAN connection service on the router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Igd {
    pub addr: SocketAddr,
    pub path: String,
    pub service_type: String,
    pub model: Option<String>,
}

/// A SOAP fault (or transport trouble: `code` None).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub code: Option<u32>,
    pub text: String,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(c) => write!(f, "{} ({c})", self.text),
            None => f.write_str(&self.text),
        }
    }
}

fn transport(e: impl std::fmt::Display) -> Fault {
    Fault {
        code: None,
        text: e.to_string(),
    }
}

// ---- small XML helpers --------------------------------------------------------------------------

pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Text of the first `<tag>..</tag>` element, namespace prefix ignored.
pub fn xml_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(i) = xml[from..].find(&format!("{tag}>")) {
        let at = from + i;
        let start = at + tag.len() + 1;
        from = start;
        let head = &xml[..at];
        let open = head.rfind('<')?;
        let prefix = &head[open + 1..];
        let prefix_ok = prefix.is_empty()
            || (prefix.ends_with(':')
                && prefix[..prefix.len() - 1]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if !prefix_ok {
            continue;
        }
        let rest = &xml[start..];
        let mut j = 0;
        while let Some(k) = rest[j..].find("</") {
            let c = j + k + 2;
            let name = rest[c..].split('>').next().unwrap_or("");
            if name == tag || name.rsplit(':').next() == Some(tag) {
                return Some(&rest[..j + k]);
            }
            j = c;
        }
        return None;
    }
    None
}

/// Every `<tag>..</tag>` block (no nesting of the same tag).
fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open) {
        let s = from + i + open.len();
        let Some(e) = xml[s..].find(&close) else {
            break;
        };
        out.push(&xml[s..s + e]);
        from = s + e + close.len();
    }
    out
}

// ---- HTTP ---------------------------------------------------------------------------------------

/// `http://a.b.c.d[:port]/path` with an IPv4 literal host.
pub fn parse_url(u: &str) -> Option<(SocketAddr, String)> {
    let rest = u.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (hostport, 80),
    };
    let ip: Ipv4Addr = host.parse().ok()?;
    Some((SocketAddr::new(ip.into(), port), path))
}

/// Resolve a description's `controlURL` against its base.
pub fn join_url(base: &str, href: &str) -> Option<String> {
    if href.starts_with("http://") {
        return Some(href.to_string());
    }
    let (addr, path) = parse_url(base)?;
    let abs = if href.starts_with('/') {
        href.to_string()
    } else {
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        format!("{dir}/{href}")
    };
    Some(format!("http://{addr}{abs}"))
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let n = usize::from_str_radix(
            std::str::from_utf8(&b[..eol])
                .ok()?
                .split(';')
                .next()?
                .trim(),
            16,
        )
        .ok()?;
        b = &b[eol + 2..];
        if n == 0 {
            return Some(out);
        }
        if b.len() < n + 2 {
            return None;
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

/// Status and body of the reply. `Connection: close`, so the body ends at EOF.
async fn http(addr: SocketAddr, request: String, limit: Duration) -> Result<(u16, String), Fault> {
    let work = async {
        let mut s = TcpStream::connect(addr).await.map_err(transport)?;
        s.write_all(request.as_bytes()).await.map_err(transport)?;
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = s.read(&mut chunk).await.map_err(transport)?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if raw.len() > MAX_BODY + 8192 {
                return Err(transport("reply larger than 64 KiB"));
            }
        }
        Ok(raw)
    };
    let raw = tokio::time::timeout(limit, work)
        .await
        .map_err(|_| transport("timed out"))??;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| transport("no HTTP header"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| transport("bad status line"))?;
    let mut body = raw[split + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body).ok_or_else(|| transport("bad chunked body"))?;
    }
    if body.len() > MAX_BODY {
        return Err(transport("reply larger than 64 KiB"));
    }
    Ok((status, String::from_utf8_lossy(&body).to_string()))
}

async fn http_get(addr: SocketAddr, path: &str, limit: Duration) -> Result<String, Fault> {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nUser-Agent: unkvm\r\n\r\n"
    );
    let (status, body) = http(addr, req, limit).await?;
    if status != 200 {
        return Err(transport(format!("HTTP {status}")));
    }
    Ok(body)
}

/// One SOAP action; the reply body on success.
pub async fn soap(
    igd: &Igd,
    action: &str,
    args: &[(&str, String)],
    limit: Duration,
) -> Result<String, Fault> {
    let inner: String = args
        .iter()
        .map(|(k, v)| format!("<{k}>{}</{k}>", xml_escape(v)))
        .collect();
    let body = format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{st}\">{inner}</u:{action}></s:Body></s:Envelope>\r\n",
        st = xml_escape(&igd.service_type)
    );
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nUser-Agent: unkvm\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{st}#{action}\"\r\nContent-Length: {len}\r\n\r\n{body}",
        path = igd.path,
        addr = igd.addr,
        st = igd.service_type,
        len = body.len()
    );
    let (status, text) = http(igd.addr, req, limit).await?;
    if let Some(code) = xml_text(&text, "errorCode") {
        return Err(Fault {
            code: code.trim().parse().ok(),
            text: xml_text(&text, "errorDescription")
                .map(|s| xml_unescape(s.trim()))
                .unwrap_or_default(),
        });
    }
    if !(200..300).contains(&status) {
        return Err(transport(format!("HTTP {status}")));
    }
    Ok(text)
}

// ---- discovery ----------------------------------------------------------------------------------

/// Where on the gateway a description / control URL points; `None` when it points anywhere else.
fn on_gateway(url: &str, gateway: Ipv4Addr) -> Option<(SocketAddr, String)> {
    let (addr, path) = parse_url(url)?;
    // Only the host counts (tests put the "gateway" on loopback at other ports).
    (addr.ip() == std::net::IpAddr::V4(gateway)).then_some((addr, path))
}

/// SSDP M-SEARCH, answers from the gateway only. The window ends early once an answer has come
/// and half a second passed.
///
/// The search goes out twice: multicast to 239.255.255.250:1900 from this machine's address
/// toward the gateway (so it leaves on that interface, whatever the default multicast route
/// is), and unicast to the gateway's port 1900 (UPnP 1.1 allows it; it needs no multicast
/// route at all, as on Android, where the main table has none).
pub async fn ssdp_locations(t: &Target) -> Vec<String> {
    let sock = match UdpSocket::bind(SocketAddr::new(t.lan_ip.into(), 0)).await {
        Ok(s) => s,
        Err(_) => match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        },
    };
    let _ = socket_multicast_if(&sock, t.lan_ip);
    let mut dests = vec![t.ssdp];
    if let Some(u) = t.ssdp_unicast.filter(|u| *u != t.ssdp) {
        dests.push(u);
    }
    for dest in dests {
        for st in SEARCH_TARGETS {
            let m = format!("M-SEARCH * HTTP/1.1\r\nHOST: {dest}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n");
            let _ = sock.send_to(m.as_bytes(), dest).await;
        }
    }
    let mut found: Vec<String> = Vec::new();
    let mut deadline = Instant::now() + t.waits.ssdp;
    let mut buf = [0u8; 2048];
    while let Ok(Ok((n, from))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await
    {
        if from.ip() != std::net::IpAddr::V4(t.gateway) || found.len() >= MAX_DEVICES {
            continue;
        }
        let text = String::from_utf8_lossy(&buf[..n]);
        let loc = text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("location")
                .then(|| v.trim().to_string())
        });
        let Some(loc) = loc else { continue };
        if on_gateway(&loc, t.gateway).is_some() && !found.contains(&loc) {
            found.push(loc);
            deadline = deadline.min(Instant::now() + Duration::from_millis(500));
        }
    }
    found
}

/// IP_MULTICAST_IF: multicast from this socket leaves on the interface that has `ip`.
fn socket_multicast_if(sock: &UdpSocket, ip: Ipv4Addr) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let a = libc::in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    };
    // SAFETY: a valid socket and an in_addr that lives across the call.
    let r = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            std::ptr::addr_of!(a).cast(),
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The first WANIPConnection / WANPPPConnection service of a description, with its control URL on the gateway.
pub fn find_wan_service(xml: &str, location: &str, t: &Target) -> Option<Igd> {
    let base = xml_text(xml, "URLBase")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| location.to_string());
    let model = xml_text(xml, "modelName")
        .or_else(|| xml_text(xml, "friendlyName"))
        .map(|s| xml_unescape(s.trim()));
    for block in xml_blocks(xml, "service") {
        let Some(st) = xml_text(block, "serviceType").map(str::trim) else {
            continue;
        };
        if !(st.contains(":service:WANIPConnection:") || st.contains(":service:WANPPPConnection:"))
        {
            continue;
        }
        let Some(ctl) = xml_text(block, "controlURL").and_then(|c| join_url(&base, c.trim()))
        else {
            continue;
        };
        if let Some((addr, path)) = on_gateway(&ctl, t.gateway) {
            return Some(Igd {
                addr,
                path,
                service_type: st.to_string(),
                model,
            });
        }
    }
    None
}

/// Every WAN connection service the gateway offers (at most three devices answer).
pub async fn discover(t: &Target) -> Vec<Igd> {
    let mut out = Vec::new();
    for loc in ssdp_locations(t).await {
        let Some((addr, path)) = parse_url(&loc) else {
            continue;
        };
        let Ok(xml) = http_get(addr, &path, t.waits.http).await else {
            continue;
        };
        if let Some(igd) = find_wan_service(&xml, &loc, t) {
            out.push(igd);
        }
    }
    out
}

// ---- actions ------------------------------------------------------------------------------------

fn proto_name(p: Proto) -> &'static str {
    match p {
        Proto::Udp => "UDP",
        Proto::Tcp => "TCP",
    }
}

pub async fn external_ip(igd: &Igd, t: &Target) -> Option<Ipv4Addr> {
    let r = soap(igd, "GetExternalIPAddress", &[], t.waits.http)
        .await
        .ok()?;
    xml_text(&r, "NewExternalIPAddress")?.trim().parse().ok()
}

pub async fn add_mapping(
    igd: &Igd,
    t: &Target,
    p: Proto,
    internal: u16,
    external: u16,
    lease: u32,
    description: &str,
) -> Result<(), Fault> {
    let args = [
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", proto_name(p).to_string()),
        ("NewInternalPort", internal.to_string()),
        ("NewInternalClient", t.lan_ip.to_string()),
        ("NewEnabled", "1".to_string()),
        ("NewPortMappingDescription", description.to_string()),
        ("NewLeaseDuration", lease.to_string()),
    ];
    soap(igd, "AddPortMapping", &args, t.waits.http)
        .await
        .map(|_| ())
}

/// What the router holds for an external port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Absent,
    Present {
        client: String,
        internal: u16,
        lease: Option<u32>,
    },
    Unknown(String),
}

pub async fn get_entry(igd: &Igd, t: &Target, p: Proto, external: u16) -> Entry {
    let args = [
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", proto_name(p).to_string()),
    ];
    match soap(igd, "GetSpecificPortMappingEntry", &args, t.waits.http).await {
        Ok(r) => {
            let client = xml_text(&r, "NewInternalClient").map(|s| s.trim().to_string());
            let internal = xml_text(&r, "NewInternalPort").and_then(|s| s.trim().parse().ok());
            match (client, internal) {
                (Some(client), Some(internal)) => Entry::Present {
                    client,
                    internal,
                    lease: xml_text(&r, "NewLeaseDuration").and_then(|s| s.trim().parse().ok()),
                },
                _ => Entry::Unknown("incomplete answer".into()),
            }
        }
        Err(Fault {
            code: Some(714), ..
        }) => Entry::Absent,
        Err(e) => Entry::Unknown(e.to_string()),
    }
}

/// `true` also when the router says there was none (714).
pub async fn delete_mapping(igd: &Igd, t: &Target, p: Proto, external: u16) -> bool {
    let args = [
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", proto_name(p).to_string()),
    ];
    match soap(igd, "DeletePortMapping", &args, t.waits.http).await {
        Ok(_) => true,
        Err(e) => e.code == Some(714),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn xml_helpers() {
        let x = "<a><u:NewExternalIPAddress>1.2.3.4</u:NewExternalIPAddress><errorCode>718</errorCode></a>";
        assert_eq!(xml_text(x, "NewExternalIPAddress"), Some("1.2.3.4"));
        assert_eq!(xml_text(x, "errorCode"), Some("718"));
        assert_eq!(xml_text(x, "nope"), None);
        assert_eq!(xml_unescape(&xml_escape("a<b>&\"'")), "a<b>&\"'");
        // a tag that only ends in the name is not the tag
        assert_eq!(
            xml_text("<xcontrolURL>no</xcontrolURL>", "controlURL"),
            None
        );
    }

    #[test]
    fn urls() {
        let (a, p) = parse_url("http://192.168.1.1:5000/rootDesc.xml").unwrap();
        assert_eq!(
            (a.to_string(), p.as_str()),
            ("192.168.1.1:5000".to_string(), "/rootDesc.xml")
        );
        assert_eq!(parse_url("http://10.0.0.1").unwrap().1, "/");
        assert!(parse_url("https://10.0.0.1/").is_none());
        assert!(parse_url("http://router.local/x").is_none());
        assert_eq!(
            join_url("http://10.0.0.1:80/a/desc.xml", "/ctl").unwrap(),
            "http://10.0.0.1:80/ctl"
        );
        assert_eq!(
            join_url("http://10.0.0.1:80/a/desc.xml", "ctl").unwrap(),
            "http://10.0.0.1:80/a/ctl"
        );
        assert_eq!(
            join_url("http://10.0.0.1/a", "http://6.6.6.6/x").unwrap(),
            "http://6.6.6.6/x"
        );
    }

    #[test]
    fn chunked() {
        assert_eq!(
            dechunk(b"5\r\nhello\r\n3;x=1\r\n!!!\r\n0\r\n\r\n").unwrap(),
            b"hello!!!"
        );
        assert!(dechunk(b"zz\r\n").is_none());
    }

    pub const DESC: &str = r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device><friendlyName>Fake</friendlyName><modelName>FakeRouter 9</modelName>
<deviceList><device><deviceList><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType><controlURL>/common</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/ctl/ip</controlURL></service>
</serviceList></device></deviceList></device></deviceList></device></root>"#;

    #[test]
    fn finds_the_wan_service_on_the_gateway_only() {
        let t = Target::new(
            Ipv4Addr::new(192, 168, 1, 1),
            Ipv4Addr::new(192, 168, 1, 20),
        );
        let igd = find_wan_service(DESC, "http://192.168.1.1:5000/desc.xml", &t).unwrap();
        assert_eq!(igd.addr.to_string(), "192.168.1.1:5000");
        assert_eq!(igd.path, "/ctl/ip");
        assert_eq!(igd.model.as_deref(), Some("FakeRouter 9"));
        // a control URL naming another host is not believed
        let evil = DESC.replace("/ctl/ip", "http://6.6.6.6/ctl");
        assert!(find_wan_service(&evil, "http://192.168.1.1:5000/desc.xml", &t).is_none());
        // a description on another host: its relative control URL lands there too
        assert!(find_wan_service(DESC, "http://6.6.6.6/desc.xml", &t).is_none());
    }
}
