// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A fake home router on loopback: SSDP, an IGD over HTTP, NAT-PMP and PCP. Tests only.

use super::net::Target;
use super::upnp::{xml_text, xml_unescape};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

#[derive(Default)]
pub struct FakeState {
    pub upnp: bool,
    pub natpmp: bool,
    pub pcp: bool,
    /// UPnP: only permanent leases (error 725 for lease != 0).
    pub permanent_only: bool,
    /// UPnP: entries other clients hold: (proto, external port) -> client
    pub held_by_other: HashMap<(String, u16), String>,
    /// UPnP: the table: (proto, external) -> (client, internal, lease, description)
    pub entries: HashMap<(String, u16), (String, u16, u32, String)>,
    pub adds: Vec<(String, u16, u16, u32)>,
    pub deletes: Vec<(String, u16)>,
    pub ext_ip: Option<Ipv4Addr>,
    /// UPnP: answer GetExternalIPAddress with an empty address (MiniUPnPd behind another NAT).
    pub ext_ip_blank: bool,
    /// NAT-PMP / PCP: the router's epoch as reported
    pub epoch: u32,
    /// NAT-PMP: result code to answer map requests with
    pub pmp_result: u16,
    /// NAT-PMP: give this external port instead of the one asked
    pub pmp_force_ext: Option<u16>,
    /// PCP: result code for MAP
    pub pcp_result: u8,
    /// PCP: CANNOT_PROVIDE_EXTERNAL for any port but this one (0 = any)
    pub pcp_only_port: Option<u16>,
    /// NAT-PMP / PCP: mappings made: (proto, internal) -> external
    pub maps: HashMap<(&'static str, u16), u16>,
    pub map_requests: Vec<(&'static str, u16, u16, u32)>,
    pub ssdp_requests: u32,
}

pub struct Fake {
    pub state: Arc<Mutex<FakeState>>,
    pub target: Target,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Fake {
    pub fn with(f: impl FnOnce(&mut FakeState)) -> FakeState {
        let mut s = FakeState {
            ext_ip: Some(Ipv4Addr::new(203, 0, 113, 7)),
            epoch: 1000,
            ..FakeState::default()
        };
        f(&mut s);
        s
    }

    pub fn reboot(&self, new_epoch: u32) {
        let mut s = self.state.lock().unwrap();
        s.entries.clear();
        s.maps.clear();
        s.epoch = new_epoch;
    }
}

pub async fn start(state: FakeState) -> Fake {
    let state = Arc::new(Mutex::new(state));
    let mut tasks = Vec::new();

    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http.local_addr().unwrap().port();
    let st = state.clone();
    tasks.push(tokio::spawn(async move {
        while let Ok((s, _)) = http.accept().await {
            let st = st.clone();
            tokio::spawn(async move { serve_http(s, st).await });
        }
    }));

    let ssdp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ssdp_addr = ssdp.local_addr().unwrap();
    let st = state.clone();
    tasks.push(tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        while let Ok((_, from)) = ssdp.recv_from(&mut buf).await {
            let upnp = {
                let mut s = st.lock().unwrap();
                s.ssdp_requests += 1;
                s.upnp
            };
            if upnp {
                let reply = format!("HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLOCATION: http://127.0.0.1:{http_port}/desc.xml\r\nSERVER: fake/1 UPnP/1.1\r\nST: upnp:rootdevice\r\n\r\n");
                let _ = ssdp.send_to(reply.as_bytes(), from).await;
            }
        }
    }));

    let pmp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let pmp_port = pmp.local_addr().unwrap().port();
    let st = state.clone();
    tasks.push(tokio::spawn(async move {
        let mut buf = [0u8; 128];
        while let Ok((n, from)) = pmp.recv_from(&mut buf).await {
            let reply = handle_pmp(&st, &buf[..n]);
            if let Some(r) = reply {
                let _ = pmp.send_to(&r, from).await;
            }
        }
    }));

    let mut target = Target::new(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
    target.ssdp = ssdp_addr;
    target.ssdp_unicast = None;
    target.pmp_port = pmp_port;
    target.waits.ssdp = std::time::Duration::from_millis(400);
    target.waits.udp_first = std::time::Duration::from_millis(100);
    target.waits.udp_tries = 3;
    target.waits.http = std::time::Duration::from_secs(2);
    Fake {
        state,
        target,
        tasks,
    }
}

fn handle_pmp(st: &Arc<Mutex<FakeState>>, b: &[u8]) -> Option<Vec<u8>> {
    let mut s = st.lock().unwrap();
    match b.first()? {
        0 if s.natpmp => {
            let epoch = s.epoch.to_be_bytes();
            if b.len() == 2 && b[1] == 0 {
                let mut r = vec![0, 128, 0, 0];
                r.extend_from_slice(&epoch);
                r.extend_from_slice(&s.ext_ip?.octets());
                return Some(r);
            }
            if b.len() == 12 && (b[1] == 1 || b[1] == 2) {
                let proto = if b[1] == 1 { "udp" } else { "tcp" };
                let internal = u16::from_be_bytes([b[4], b[5]]);
                let asked = u16::from_be_bytes([b[6], b[7]]);
                let lease = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
                s.map_requests.push((proto, internal, asked, lease));
                let result = s.pmp_result;
                let mut ext = s
                    .pmp_force_ext
                    .unwrap_or(if asked == 0 { internal } else { asked });
                if lease == 0 {
                    s.maps.remove(&(proto, internal));
                    ext = 0;
                } else if result == 0 {
                    s.maps.insert((proto, internal), ext);
                }
                let mut r = vec![0, 128 + b[1]];
                r.extend_from_slice(&result.to_be_bytes());
                r.extend_from_slice(&epoch);
                r.extend_from_slice(&internal.to_be_bytes());
                r.extend_from_slice(&ext.to_be_bytes());
                r.extend_from_slice(&lease.to_be_bytes());
                return Some(r);
            }
            None
        }
        2 if s.pcp && b.len() >= 24 => {
            let mut r = vec![0u8; 24];
            r[0] = 2;
            r[1] = 0x80 | (b[1] & 0x7f);
            r[8..12].copy_from_slice(&s.epoch.to_be_bytes());
            if b[1] == 0 {
                return Some(r);
            }
            if b[1] == 1 && b.len() == 60 {
                let proto = if b[36] == 17 { "udp" } else { "tcp" };
                let lifetime = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                let internal = u16::from_be_bytes([b[40], b[41]]);
                let asked = u16::from_be_bytes([b[42], b[43]]);
                s.map_requests.push((proto, internal, asked, lifetime));
                let mut result = s.pcp_result;
                let mut ext = if asked == 0 { internal } else { asked };
                if let Some(only) = s.pcp_only_port {
                    if ext != only && only != 0 {
                        result = 11;
                    }
                }
                if result == 0 {
                    if lifetime == 0 {
                        s.maps.remove(&(proto, internal));
                    } else {
                        s.maps.insert((proto, internal), ext);
                    }
                } else {
                    ext = s.pcp_only_port.unwrap_or(0);
                }
                r.resize(60, 0);
                r[3] = result;
                r[4..8].copy_from_slice(&lifetime.to_be_bytes());
                r[24..36].copy_from_slice(&b[24..36]);
                r[36] = b[36];
                r[40..42].copy_from_slice(&internal.to_be_bytes());
                r[42..44].copy_from_slice(&ext.to_be_bytes());
                r[54] = 0xff;
                r[55] = 0xff;
                r[56..60].copy_from_slice(&s.ext_ip.unwrap_or(Ipv4Addr::UNSPECIFIED).octets());
                return Some(r);
            }
            None
        }
        // a router that does not speak the protocol of the request answers with an error or not at all
        2 if s.natpmp && !s.pcp => Some(vec![0, 0x81 - 1, 0, 1, 0, 0, 0, 0]),
        _ => None,
    }
}

async fn serve_http(mut s: tokio::net::TcpStream, st: Arc<Mutex<FakeState>>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let Ok(n) = s.read(&mut buf).await else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&raw).to_string();
        if let Some(i) = text.find("\r\n\r\n") {
            let len = text[..i]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if raw.len() >= i + 4 + len {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let (status, body) = if text.starts_with("GET /desc.xml") {
        (200, super::upnp::tests::DESC.replace("/ctl/ip", "/ctl"))
    } else if text.starts_with("POST /ctl") {
        soap_reply(&st, &text)
    } else {
        (404, String::new())
    };
    let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = s.write_all(resp.as_bytes()).await;
    let _ = s.shutdown().await;
}

fn fault(code: u32, text: &str) -> (u16, String) {
    (500, format!("<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>{code}</errorCode><errorDescription>{text}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"))
}

fn soap_reply(st: &Arc<Mutex<FakeState>>, req: &str) -> (u16, String) {
    let action = req
        .lines()
        .find_map(|l| l.strip_prefix("SOAPAction: "))
        .and_then(|v| v.split('#').nth(1))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_default();
    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
    let arg = |k: &str| xml_text(body, k).map(xml_unescape).unwrap_or_default();
    let proto = arg("NewProtocol").to_lowercase();
    let ext: u16 = arg("NewExternalPort").parse().unwrap_or(0);
    let mut s = st.lock().unwrap();
    match action.as_str() {
        "GetExternalIPAddress" if s.ext_ip_blank => (200, "<s:Envelope><s:Body><u:R><NewExternalIPAddress></NewExternalIPAddress></u:R></s:Body></s:Envelope>".to_string()),
        "GetExternalIPAddress" => match s.ext_ip {
            Some(ip) => (200, format!("<s:Envelope><s:Body><u:R><NewExternalIPAddress>{ip}</NewExternalIPAddress></u:R></s:Body></s:Envelope>")),
            None => fault(501, "Action Failed"),
        },
        "AddPortMapping" => {
            let client = arg("NewInternalClient");
            let internal: u16 = arg("NewInternalPort").parse().unwrap_or(0);
            let lease: u32 = arg("NewLeaseDuration").parse().unwrap_or(0);
            s.adds.push((proto.clone(), ext, internal, lease));
            if s.permanent_only && lease != 0 {
                return fault(725, "OnlyPermanentLeasesSupported");
            }
            if s.held_by_other.contains_key(&(proto.clone(), ext)) {
                return fault(718, "ConflictInMappingEntry");
            }
            if let Some((c, i, _, _)) = s.entries.get(&(proto.clone(), ext)) {
                if *c != client || *i != internal {
                    return fault(718, "ConflictInMappingEntry");
                }
            }
            let d = arg("NewPortMappingDescription");
            s.entries.insert((proto, ext), (client, internal, lease, d));
            (200, "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>".into())
        }
        "GetSpecificPortMappingEntry" => {
            if let Some(c) = s.held_by_other.get(&(proto.clone(), ext)) {
                return (200, format!("<r><NewInternalPort>1234</NewInternalPort><NewInternalClient>{c}</NewInternalClient><NewLeaseDuration>0</NewLeaseDuration></r>"));
            }
            match s.entries.get(&(proto, ext)) {
                Some((c, i, l, _)) => (200, format!("<r><NewInternalPort>{i}</NewInternalPort><NewInternalClient>{c}</NewInternalClient><NewLeaseDuration>{l}</NewLeaseDuration></r>")),
                None => fault(714, "NoSuchEntryInArray"),
            }
        }
        "DeletePortMapping" => {
            s.deletes.push((proto.clone(), ext));
            match s.entries.remove(&(proto, ext)) {
                Some(_) => (200, "<r/>".into()),
                None => fault(714, "NoSuchEntryInArray"),
            }
        }
        _ => fault(401, "Invalid Action"),
    }
}
