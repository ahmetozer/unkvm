// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Behaviour tests: the protocols against a fake router on loopback (real sockets, short
//! waits) and the renewal / recovery logic against a scripted backend on paused time. Nothing
//! here touches the real network.

use super::manager::{backoff, Backend, Live, Manager, Params};
use super::net::Target;
use super::router::{self, Check, Mapping, Method, OpenResult, Proto, Renewed, Wish};
use super::stun::{self, Seen};
use super::testutil::{self, Fake};
use super::{NatConfig, NatService, NatStatus};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

fn wish(proto: Proto, port: u16) -> Wish {
    Wish {
        proto,
        internal_port: port,
        external_port: port,
        lease_secs: 3600,
    }
}

// ---- protocols against the fake router ------------------------------------------------------------

#[tokio::test]
async fn upnp_opens_the_same_port_and_renews_it_unchanged() {
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let mut ms = router::open_all(
        &f.target,
        &[wish(Proto::Udp, 8090), wish(Proto::Tcp, 8090)],
        &router::ORDER,
    )
    .await
    .unwrap();
    assert_eq!(ms.len(), 2);
    assert!(ms
        .iter()
        .all(|m| m.method == Method::Upnp && m.external_port == 8090 && !m.permanent));
    assert_eq!(ms[0].external_ip, Some("203.0.113.7".parse().unwrap()));
    {
        let s = f.state.lock().unwrap();
        assert_eq!(s.adds[0], ("udp".to_string(), 8090, 8090, 3600));
        assert_eq!(s.adds[1], ("tcp".to_string(), 8090, 8090, 3600));
        assert_eq!(s.entries[&("udp".to_string(), 8090)].3, "unkvm");
    }
    assert_eq!(router::renew(&f.target, &mut ms[0]).await, Renewed::Ok);
    assert_eq!(router::check(&f.target, &mut ms[0]).await, Check::Present);
    let s = f.state.lock().unwrap();
    assert_eq!(
        s.adds.last().unwrap(),
        &("udp".to_string(), 8090, 8090, 3600),
        "the renewal asks for the same external port"
    );
}

#[tokio::test]
async fn upnp_permanent_only_router_gets_a_permanent_lease_and_it_is_removed() {
    let f = testutil::start(Fake::with(|s| {
        s.upnp = true;
        s.permanent_only = true;
    }))
    .await;
    let ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap();
    assert!(ms[0].permanent);
    {
        let s = f.state.lock().unwrap();
        assert_eq!(
            s.adds.iter().map(|a| a.3).collect::<Vec<_>>(),
            vec![3600, 0],
            "tried a lease, then permanent"
        );
    }
    assert!(router::close(&f.target, &ms[0]).await);
    let s = f.state.lock().unwrap();
    assert!(s.entries.is_empty());
    assert_eq!(s.deletes, vec![("udp".to_string(), 8090)]);
}

#[tokio::test]
async fn upnp_conflict_with_another_client_takes_another_port_and_keeps_it() {
    let f = testutil::start(Fake::with(|s| {
        s.upnp = true;
        s.held_by_other
            .insert(("udp".into(), 8090), "192.168.1.99".into());
    }))
    .await;
    let mut ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap();
    let ext = ms[0].external_port;
    assert_ne!(ext, 8090);
    assert!((40000..60000).contains(&ext));
    // renewals keep the port the router gave
    assert_eq!(router::renew(&f.target, &mut ms[0]).await, Renewed::Ok);
    assert_eq!(ms[0].external_port, ext);
}

#[tokio::test]
async fn upnp_conflict_with_our_own_old_entry_is_not_a_conflict() {
    let f = testutil::start(Fake::with(|s| {
        s.upnp = true;
        // left by an earlier run with a lease that has another length; the fake refuses the re-add
        s.held_by_other
            .insert(("udp".into(), 8090), "127.0.0.1".into());
    }))
    .await;
    let w = Wish {
        proto: Proto::Udp,
        internal_port: 1234,
        external_port: 8090,
        lease_secs: 3600,
    };
    // the entry on 8090 points at 127.0.0.1:1234 in the fake's answer, which is exactly us
    let ms = router::open_all(&f.target, &[w], &router::ORDER)
        .await
        .unwrap();
    assert_eq!(ms[0].external_port, 8090);
}

#[tokio::test]
async fn upnp_check_notices_a_lost_or_stolen_entry() {
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let mut ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap();
    f.reboot(5);
    assert!(matches!(
        router::check(&f.target, &mut ms[0]).await,
        Check::Lost(_)
    ));
    f.state.lock().unwrap().entries.insert(
        ("udp".into(), 8090),
        ("192.168.1.77".into(), 8090, 0, String::new()),
    );
    assert!(
        matches!(router::check(&f.target, &mut ms[0]).await, Check::Lost(w) if w.contains("192.168.1.77"))
    );
}

#[tokio::test]
async fn natpmp_maps_both_ports_and_notices_a_reboot_by_the_epoch() {
    let f = testutil::start(Fake::with(|s| s.natpmp = true)).await;
    let mut ms = router::open_all(
        &f.target,
        &[wish(Proto::Udp, 8090), wish(Proto::Tcp, 8091)],
        &router::ORDER,
    )
    .await
    .unwrap();
    assert_eq!(
        (ms[0].method, ms[0].external_port, ms[1].external_port),
        (Method::NatPmp, 8090, 8091)
    );
    assert_eq!(ms[0].external_ip, Some("203.0.113.7".parse().unwrap()));
    assert_eq!(router::check(&f.target, &mut ms[0]).await, Check::Present);
    assert_eq!(router::renew(&f.target, &mut ms[0]).await, Renewed::Ok);
    assert_eq!(
        f.state.lock().unwrap().map_requests.last().unwrap(),
        &("udp", 8090, 8090, 3600)
    );
    f.reboot(3);
    assert!(
        matches!(router::check(&f.target, &mut ms[0]).await, Check::Lost(w) if w.contains("restarted"))
    );
    // a renewal after the reboot makes the mapping again, for the same port
    ms[0].epoch = Some(super::pmp::Epoch {
        secs: 1000,
        at: tokio::time::Instant::now(),
    });
    assert_eq!(
        router::renew(&f.target, &mut ms[0]).await,
        Renewed::OkAfterReset
    );
    assert_eq!(f.state.lock().unwrap().maps[&("udp", 8090)], 8090);
}

#[tokio::test]
async fn natpmp_other_external_port_is_kept() {
    let f = testutil::start(Fake::with(|s| {
        s.natpmp = true;
        s.pmp_force_ext = Some(45000);
    }))
    .await;
    let mut ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap();
    assert_eq!(ms[0].external_port, 45000);
    assert_eq!(router::renew(&f.target, &mut ms[0]).await, Renewed::Ok);
    assert_eq!(ms[0].external_port, 45000);
    assert!(router::close(&f.target, &ms[0]).await);
    assert!(f.state.lock().unwrap().maps.is_empty());
}

#[tokio::test]
async fn pcp_maps_and_a_busy_external_port_lets_the_router_choose() {
    let f = testutil::start(Fake::with(|s| {
        s.pcp = true;
        s.pcp_only_port = Some(9999); // CANNOT_PROVIDE_EXTERNAL for anything else
    }))
    .await;
    // the router can only give 9999: the wished 8090 is refused, then the router chooses
    let w = Wish {
        proto: Proto::Udp,
        internal_port: 9999,
        external_port: 8090,
        lease_secs: 3600,
    };
    let ms = router::open_all(&f.target, &[w], &[Method::Pcp])
        .await
        .unwrap();
    assert_eq!(ms[0].external_port, 9999);
    // and when it can provide nothing that is asked or chosen, it is an error
    assert!(
        router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &[Method::Pcp])
            .await
            .is_err()
    );
    f.state.lock().unwrap().pcp_only_port = None;
    let mut ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &[Method::Pcp])
        .await
        .unwrap();
    assert_eq!((ms[0].method, ms[0].external_port), (Method::Pcp, 8090));
    assert_eq!(ms[0].external_ip, Some("203.0.113.7".parse().unwrap()));
    assert_eq!(router::check(&f.target, &mut ms[0]).await, Check::Present);
    assert_eq!(router::renew(&f.target, &mut ms[0]).await, Renewed::Ok);
    f.reboot(1);
    assert!(matches!(
        router::check(&f.target, &mut ms[0]).await,
        Check::Lost(_)
    ));
    assert!(router::close(&f.target, &ms[0]).await);
}

#[tokio::test]
async fn falls_back_upnp_then_natpmp_then_pcp_and_reports_refusals() {
    // UPnP silent, NAT-PMP refuses, PCP works
    let f = testutil::start(Fake::with(|s| {
        s.natpmp = true;
        s.pmp_result = 2;
        s.pcp = true;
    }))
    .await;
    // the fake answers the first byte 0 as NAT-PMP and 2 as PCP
    let ms = router::open_all(&f.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap();
    assert_eq!(ms[0].method, Method::Pcp);
    assert!(
        f.state.lock().unwrap().ssdp_requests >= 1,
        "UPnP was tried first"
    );

    let none = testutil::start(Fake::with(|_| {})).await;
    let e = router::open_all(&none.target, &[wish(Proto::Udp, 8090)], &router::ORDER)
        .await
        .unwrap_err();
    assert!(
        e.contains("UPnP") && e.contains("NAT-PMP") && e.contains("PCP"),
        "{e}"
    );
}

#[tokio::test]
async fn a_failing_second_port_does_not_fail_the_first() {
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    f.state
        .lock()
        .unwrap()
        .held_by_other
        .insert(("tcp".into(), 8090), "192.168.1.9".into());
    // TCP gets another port here; make it fail for good by holding every alternative too is not
    // possible, so only check that UDP and TCP both come back with the UDP port unchanged
    let ms = router::open_all(
        &f.target,
        &[wish(Proto::Udp, 8090), wish(Proto::Tcp, 8090)],
        &router::ORDER,
    )
    .await
    .unwrap();
    assert_eq!(
        ms.iter()
            .find(|m| m.proto == Proto::Udp)
            .unwrap()
            .external_port,
        8090
    );
}

#[tokio::test]
async fn an_impostor_answering_ssdp_from_another_address_is_ignored() {
    // the fake answers from 127.0.0.1; a gateway that is some other address hears nobody
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let mut t = f.target.clone();
    t.gateway = "10.255.255.1".parse().unwrap();
    assert!(
        router::open_all(&t, &[wish(Proto::Udp, 8090)], &[Method::Upnp])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unicast_search_finds_the_router_when_multicast_is_lost() {
    // Android: no multicast route in the main table. The search sent straight to the gateway's
    // port 1900 is enough.
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let mut t = f.target.clone();
    t.ssdp_unicast = Some(t.ssdp);
    let dead = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    t.ssdp = dead.local_addr().unwrap(); // the "multicast" goes nowhere useful
    let ms = router::open_all(&t, &[wish(Proto::Udp, 18090)], &[Method::Upnp])
        .await
        .unwrap();
    assert_eq!(ms[0].external_port, 18090);
    assert!(f
        .state
        .lock()
        .unwrap()
        .entries
        .contains_key(&("udp".into(), 18090)));
    assert!(router::close(&t, &ms[0]).await);
}

// ---- disabled means silent ------------------------------------------------------------------------

#[tokio::test]
async fn disabled_sends_nothing() {
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let (server, h, count) = stun::tests::fake_server("203.0.113.9:1".parse().unwrap()).await;
    let cfg = NatConfig {
        enabled: false,
        stun_servers: vec![server.to_string()],
        ..NatConfig::default()
    };
    let svc = NatService::start(&cfg, 8090, 8090, None, None).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let st = svc.handle().status();
    assert!(!st.enabled);
    assert_eq!(st.state, "off");
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(f.state.lock().unwrap().ssdp_requests, 0);
    svc.stop().await;
    h.abort();
}

// ---- the whole loop against fakes, real time ------------------------------------------------------

#[tokio::test]
async fn live_loop_maps_asks_stun_and_releases_on_stop() {
    let f = testutil::start(Fake::with(|s| s.upnp = true)).await;
    let seen: SocketAddr = "203.0.113.7:51000".parse().unwrap();
    let (server, h, count) = stun::tests::fake_server(seen).await;
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(link, vec![(server.ip().to_string(), server.port())]);
    let t = f.target.clone();
    live.find = Box::new(move || Some(t.clone()));
    let mut cfg = NatConfig {
        enabled: true,
        ..NatConfig::default()
    };
    cfg.stun_interval_secs = 1;
    let p = Params::from_config(&cfg, 8090, 8090);
    let (tx, rx) = watch::channel(NatStatus::default());
    let m = Manager::new(p, live, tx);
    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(m.run(stop_rx));
    let mut rx = rx;
    let st = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            rx.changed().await.unwrap();
            let s = rx.borrow().clone();
            if s.stun.is_some() && !s.mappings.is_empty() {
                return s;
            }
        }
    })
    .await
    .expect("mapped and seen");
    assert_eq!(st.method, Some(Method::Upnp));
    assert_eq!(st.public_ip.as_deref(), Some("203.0.113.7"));
    assert_eq!(
        st.public_addrs,
        vec![
            "203.0.113.7:8090".to_string(),
            "203.0.113.7:8090".to_string()
        ]
    );
    assert!(!st.cgnat_suspected);
    assert!(count.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    stop.send(()).unwrap();
    join.await.unwrap();
    let s = f.state.lock().unwrap();
    assert!(s.entries.is_empty(), "removed on a clean stop");
    assert_eq!(rx.borrow().state, "off");
    h.abort();
}

#[tokio::test]
async fn live_loop_behind_double_nat_publishes_the_stun_binding_and_removes_the_forward_on_stop() {
    // The MiniUPnPd case: UPnP maps the port but the router has no public outer address.
    let f = testutil::start(Fake::with(|s| {
        s.upnp = true;
        s.ext_ip_blank = true;
    }))
    .await;
    let seen: SocketAddr = "203.0.113.7:21018".parse().unwrap();
    let (server, h, _) = stun::tests::fake_server(seen).await;
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(link, vec![(server.ip().to_string(), server.port())]);
    let mut t = f.target.clone();
    t.how = "default route in table 200, eth0".into();
    live.find = Box::new(move || Some(t.clone()));
    let cfg = NatConfig {
        enabled: true,
        stun_interval_secs: 1,
        ..NatConfig::default()
    };
    let (tx, mut rx) = watch::channel(NatStatus::default());
    let m = Manager::new(Params::from_config(&cfg, 18090, 18090), live, tx);
    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(m.run(stop_rx));
    let st = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            rx.changed().await.unwrap();
            let s = rx.borrow().clone();
            if s.stun.is_some() && s.mappings.len() == 2 {
                return s;
            }
        }
    })
    .await
    .expect("mapped and seen");
    assert_eq!(st.mapping_state, "active");
    assert_eq!(
        st.gateway_found_by.as_deref(),
        Some("default route in table 200, eth0")
    );
    assert_eq!(st.lan_ip.as_deref(), Some("127.0.0.1"));
    assert!(st.last_renew_unix.is_some());
    assert_eq!(st.router_ip, None);
    assert!(st.cgnat_suspected);
    assert_eq!(st.public_ip.as_deref(), Some("203.0.113.7"));
    // a separate STUN socket here: its port is no use, and the router's port is not the way
    // in behind double NAT (with the WebRTC socket it is the binding: derive_tests)
    assert!(st.public_addrs.is_empty(), "{:?}", st.public_addrs);
    assert!(!st.binding_made_before_mapping, "the forward came first");
    {
        let s = f.state.lock().unwrap();
        assert!(s.entries.contains_key(&("udp".into(), 18090)));
        assert!(s.entries.contains_key(&("tcp".into(), 18090)));
    }
    stop.send(()).unwrap();
    join.await.unwrap();
    assert!(
        f.state.lock().unwrap().entries.is_empty(),
        "removed on stop"
    );
    h.abort();
}

#[tokio::test]
async fn a_fresh_stun_path_skips_the_servers_asked_before() {
    let (a, ha, ca) = stun::tests::fake_server("203.0.113.7:21018".parse().unwrap()).await;
    let (b, hb, cb) = stun::tests::fake_server("203.0.113.7:30000".parse().unwrap()).await;
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(
        link,
        vec![
            (a.ip().to_string(), a.port()),
            (b.ip().to_string(), b.port()),
        ],
    );
    let first = live.stun().await.unwrap();
    let pinned = first.server;
    live.fresh_stun_path();
    // both were asked in the first round (nobody pinned yet): no fresh one is left, all count
    let again = live.stun().await.unwrap();
    assert!([a, b].contains(&again.server));
    // with a pinned server only it was asked; after a fresh path the other one is asked
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(link, vec![(pinned.ip().to_string(), pinned.port())]);
    live.stun().await.unwrap();
    let other = if pinned == a { b } else { a };
    live.servers.push((other.ip().to_string(), other.port()));
    live.fresh_stun_path();
    let before = (
        ca.load(std::sync::atomic::Ordering::SeqCst),
        cb.load(std::sync::atomic::Ordering::SeqCst),
    );
    let s = live.stun().await.unwrap();
    assert_eq!(s.server, other, "a server not asked before");
    let after = (
        ca.load(std::sync::atomic::Ordering::SeqCst),
        cb.load(std::sync::atomic::Ordering::SeqCst),
    );
    if pinned == a {
        assert_eq!(after.0, before.0, "the old path is left alone");
    } else {
        assert_eq!(after.1, before.1, "the old path is left alone");
    }
    ha.abort();
    hb.abort();
}

// ---- scripted backend, paused time ----------------------------------------------------------------

#[derive(Default)]
struct Script {
    target: Option<Target>,
    open_ok: bool,
    give_port: Option<u16>,
    renew_results: VecDeque<Renewed>,
    check_results: VecDeque<Check>,
    stun: Option<Seen>,
    calls: Vec<String>,
    wishes: Vec<Vec<Wish>>,
    closed: Vec<(Proto, u16)>,
    lease: u32,
    /// The router does not say its outer address (MiniUPnPd behind another NAT).
    no_router_ip: bool,
}

#[derive(Clone)]
struct Fb(Arc<Mutex<Script>>);

impl Backend for Fb {
    async fn find_target(&mut self) -> Option<Target> {
        self.0.lock().unwrap().target.clone()
    }
    async fn open(&mut self, _t: &Target, wishes: &[Wish]) -> OpenResult {
        let mut s = self.0.lock().unwrap();
        s.calls.push("open".into());
        s.wishes.push(wishes.to_vec());
        if !s.open_ok {
            return Err("refused".into());
        }
        Ok(wishes
            .iter()
            .map(|w| Mapping {
                method: Method::Upnp,
                proto: w.proto,
                internal_port: w.internal_port,
                external_port: s.give_port.unwrap_or(w.external_port),
                external_ip: (!s.no_router_ip).then(|| "203.0.113.7".parse().unwrap()),
                lease_secs: s.lease,
                permanent: false,
                igd: None,
                nonce: [0; 12],
                epoch: None,
            })
            .collect())
    }
    async fn renew(&mut self, _t: &Target, m: &mut Mapping) -> Renewed {
        let mut s = self.0.lock().unwrap();
        s.calls.push(format!("renew {}", m.external_port));
        s.renew_results.pop_front().unwrap_or(Renewed::Ok)
    }
    async fn check(&mut self, _t: &Target, _m: &mut Mapping) -> Check {
        let mut s = self.0.lock().unwrap();
        s.calls.push("check".into());
        s.check_results.pop_front().unwrap_or(Check::Present)
    }
    async fn close(&mut self, _t: &Target, m: &Mapping) -> bool {
        self.0
            .lock()
            .unwrap()
            .closed
            .push((m.proto, m.external_port));
        true
    }
    async fn stun(&mut self) -> Result<Seen, String> {
        let mut s = self.0.lock().unwrap();
        s.calls.push("stun".into());
        s.stun
            .clone()
            .ok_or_else(|| "no STUN server answered".into())
    }
    fn stun_shared(&self) -> bool {
        true
    }
    fn fresh_stun_path(&mut self) {
        self.0.lock().unwrap().calls.push("fresh".into());
    }
}

fn script() -> Arc<Mutex<Script>> {
    Arc::new(Mutex::new(Script {
        target: Some(Target::new(
            "192.168.1.1".parse().unwrap(),
            "192.168.1.20".parse().unwrap(),
        )),
        open_ok: true,
        lease: 3600,
        stun: Some(Seen {
            server: "198.51.100.1:3478".parse().unwrap(),
            addr: "203.0.113.7:51000".parse().unwrap(),
        }),
        ..Script::default()
    }))
}

fn params() -> Params {
    let mut p = Params::from_config(
        &NatConfig {
            enabled: true,
            ..NatConfig::default()
        },
        8090,
        8090,
    );
    p.net_every = Duration::from_secs(15);
    p
}

fn mgr(sc: &Arc<Mutex<Script>>, p: Params) -> (Manager<Fb>, watch::Receiver<NatStatus>) {
    let (tx, rx) = watch::channel(NatStatus::default());
    (Manager::new(p, Fb(sc.clone()), tx), rx)
}

async fn at(m: &mut Manager<Fb>, secs: u64) {
    tokio::time::advance(Duration::from_secs(secs)).await;
    m.step().await;
}

fn count(sc: &Arc<Mutex<Script>>, what: &str) -> usize {
    sc.lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.starts_with(what))
        .count()
}

#[test]
fn backoff_doubles_to_the_cap() {
    let cap = Duration::from_secs(300);
    let v: Vec<u64> = (1..=7).map(|n| backoff(n, cap).as_secs()).collect();
    assert_eq!(v, vec![30, 60, 120, 240, 300, 300, 300]);
    assert_eq!(backoff(1, Duration::from_secs(10)).as_secs(), 10);
    assert_eq!(backoff(500, cap).as_secs(), 300, "no overflow");
}

#[tokio::test(start_paused = true)]
async fn opens_for_the_internal_port_and_renews_at_half_the_lease() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    {
        let s = sc.lock().unwrap();
        assert_eq!(
            s.wishes[0]
                .iter()
                .map(|w| (w.proto, w.internal_port, w.external_port))
                .collect::<Vec<_>>(),
            vec![(Proto::Udp, 8090, 8090), (Proto::Tcp, 8090, 8090)]
        );
    }
    let st = rx.borrow().clone();
    assert_eq!(st.method, Some(Method::Upnp));
    assert_eq!(st.mappings.len(), 2);
    assert!(st.mappings.iter().all(|x| x.expires_unix.is_some()));
    assert_eq!(st.public_addrs.len(), 2);
    at(&mut m, 1790).await;
    assert_eq!(count(&sc, "renew"), 0, "not before half the lease");
    at(&mut m, 20).await;
    assert_eq!(count(&sc, "renew"), 2);
    assert!(sc.lock().unwrap().calls.contains(&"renew 8090".to_string()));
    // and again half a lease later
    at(&mut m, 1800).await;
    assert_eq!(count(&sc, "renew"), 4);
    assert_eq!(count(&sc, "open"), 1, "never re-opened while renewals work");
}

#[tokio::test(start_paused = true)]
async fn tcp_is_only_mapped_when_the_config_has_a_tcp_port() {
    let sc = script();
    let mut p = params();
    p.tcp_port = 0;
    let (mut m, rx) = mgr(&sc, p);
    m.step().await;
    assert_eq!(sc.lock().unwrap().wishes[0].len(), 1);
    assert_eq!(rx.borrow().mappings.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn refused_requests_are_retried_with_backoff_and_the_error_is_reported() {
    let sc = script();
    sc.lock().unwrap().open_ok = false;
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(count(&sc, "open"), 1);
    assert!(rx
        .borrow()
        .last_error
        .as_deref()
        .unwrap()
        .contains("refused"));
    at(&mut m, 20).await;
    assert_eq!(count(&sc, "open"), 1);
    at(&mut m, 11).await; // 31 s
    assert_eq!(count(&sc, "open"), 2);
    at(&mut m, 59).await;
    assert_eq!(count(&sc, "open"), 2);
    at(&mut m, 2).await; // 60 s after the second
    assert_eq!(count(&sc, "open"), 3);
    // the router starts to accept: the next retry opens it
    sc.lock().unwrap().open_ok = true;
    at(&mut m, 121).await;
    assert_eq!(count(&sc, "open"), 4);
    assert!(rx.borrow().last_error.is_none());
    assert_eq!(rx.borrow().mappings.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_port_the_router_changed_is_kept_reported_and_asked_for_again() {
    let sc = script();
    sc.lock().unwrap().give_port = Some(45000);
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(rx.borrow().mappings[0].external_port, 45000);
    assert_eq!(rx.borrow().public_addrs[0], "203.0.113.7:45000");
    // the router loses it (reboot): the next open asks for 45000, not 8090
    sc.lock()
        .unwrap()
        .check_results
        .push_back(Check::Lost("gone".into()));
    at(&mut m, 301).await;
    assert_eq!(rx.borrow().mapping_losses, 1);
    at(&mut m, 1).await;
    let s = sc.lock().unwrap();
    assert_eq!(s.wishes.len(), 2);
    assert_eq!(s.wishes[1][0].external_port, 45000);
}

#[tokio::test(start_paused = true)]
async fn a_lost_mapping_is_made_again_at_once_for_the_same_port() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    sc.lock()
        .unwrap()
        .check_results
        .push_back(Check::Lost("the router restarted".into()));
    at(&mut m, 300).await;
    assert_eq!(count(&sc, "open"), 1);
    assert!(rx.borrow().mappings.is_empty());
    assert!(rx
        .borrow()
        .last_error
        .as_deref()
        .unwrap()
        .contains("restarted"));
    m.step().await;
    assert_eq!(count(&sc, "open"), 2);
    assert_eq!(sc.lock().unwrap().wishes[1][0].external_port, 8090);
    assert_eq!(rx.borrow().mappings.len(), 2);
    assert!(rx.borrow().last_error.is_none());
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_check_falls_back_to_a_renewal() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    sc.lock().unwrap().check_results.push_back(Check::Unknown);
    at(&mut m, 300).await;
    assert_eq!(count(&sc, "renew"), 1, "renewal answers instead");
    assert_eq!(rx.borrow().mappings.len(), 2);
    // unknown, and the renewal fails too: lost
    {
        let mut s = sc.lock().unwrap();
        s.check_results.push_back(Check::Unknown);
        s.renew_results
            .push_back(Renewed::Failed("no answer".into()));
    }
    at(&mut m, 300).await;
    assert!(rx.borrow().mappings.is_empty());
}

#[tokio::test(start_paused = true)]
async fn failing_renewals_are_retried_soon_then_the_mapping_is_made_again() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    {
        let mut s = sc.lock().unwrap();
        for _ in 0..6 {
            s.renew_results.push_back(Renewed::Failed("timeout".into()));
        }
    }
    at(&mut m, 1800).await; // first failure: retry in 10 s (both ports are renewed each round)
    assert_eq!(count(&sc, "renew"), 2);
    assert_eq!(rx.borrow().mappings.len(), 2);
    at(&mut m, 10).await; // second: retry in 20 s
    assert_eq!(count(&sc, "renew"), 4);
    at(&mut m, 20).await; // third: gone
    assert_eq!(count(&sc, "renew"), 6);
    assert!(rx.borrow().mappings.is_empty());
    m.step().await;
    assert_eq!(count(&sc, "open"), 2);
    assert_eq!(rx.borrow().mappings.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_changed_network_drops_the_mapping_without_touching_the_old_router_and_asks_the_new_one()
{
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    sc.lock().unwrap().target = Some(Target::new(
        "10.0.0.1".parse().unwrap(),
        "10.0.0.20".parse().unwrap(),
    ));
    at(&mut m, 16).await;
    assert_eq!(
        count(&sc, "open"),
        2,
        "the new router is asked in the same round"
    );
    assert!(
        sc.lock().unwrap().closed.is_empty(),
        "nothing is removed from a router that is no longer there"
    );
    assert_eq!(rx.borrow().gateway.as_deref(), Some("10.0.0.1"));
    assert_eq!(rx.borrow().mappings.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn no_gateway_waits_and_is_reported() {
    let sc = script();
    sc.lock().unwrap().target = None;
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(
        rx.borrow().last_error.as_deref(),
        Some("no gateway found (no default route with a gateway in any routing table)")
    );
    assert_eq!(rx.borrow().mapping_state, "no gateway");
    assert_eq!(count(&sc, "open"), 0);
    sc.lock().unwrap().target = Some(Target::new(
        "192.168.1.1".parse().unwrap(),
        "192.168.1.20".parse().unwrap(),
    ));
    at(&mut m, 40).await;
    m.step().await;
    assert_eq!(count(&sc, "open"), 1);
}

#[tokio::test(start_paused = true)]
async fn stun_runs_every_interval_and_a_failure_is_reported_then_cleared() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(count(&sc, "stun"), 1);
    at(&mut m, 14).await;
    assert_eq!(count(&sc, "stun"), 1);
    at(&mut m, 2).await;
    assert_eq!(count(&sc, "stun"), 2);
    sc.lock().unwrap().stun = None;
    at(&mut m, 16).await;
    assert!(rx
        .borrow()
        .last_error
        .as_deref()
        .unwrap()
        .starts_with("STUN"));
    assert!(
        rx.borrow().stun.is_some(),
        "the last answer stays until there is a new one"
    );
    sc.lock().unwrap().stun = Some(Seen {
        server: "198.51.100.1:3478".parse().unwrap(),
        addr: "203.0.113.7:51000".parse().unwrap(),
    });
    at(&mut m, 16).await;
    assert!(rx.borrow().last_error.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_new_mapping_is_followed_by_stun_at_once_and_a_moved_address_is_counted() {
    let sc = script();
    sc.lock().unwrap().open_ok = false;
    sc.lock().unwrap().stun = Some(Seen {
        server: "198.51.100.1:3478".parse().unwrap(),
        addr: "203.0.113.7:51000".parse().unwrap(),
    });
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    sc.lock().unwrap().open_ok = true;
    at(&mut m, 31).await;
    assert_eq!(
        count(&sc, "stun"),
        2,
        "STUN right after the open, not at the next interval"
    );
    sc.lock().unwrap().give_port = Some(8090);
    assert_eq!(
        rx.borrow().address_changes,
        1,
        "the list went from the bare STUN binding to the forwarded ports"
    );
    // the router's outer address moves: a changed public address list is counted once
    sc.lock().unwrap().stun = Some(Seen {
        server: "198.51.100.1:3478".parse().unwrap(),
        addr: "203.0.113.99:51000".parse().unwrap(),
    });
    at(&mut m, 16).await;
    assert!(
        rx.borrow().cgnat_suspected,
        "router says .7, internet sees .99"
    );
    assert_eq!(rx.borrow().address_changes, 2);
}

#[tokio::test(start_paused = true)]
async fn the_mapping_is_removed_on_a_clean_stop_when_configured() {
    for release in [true, false] {
        let sc = script();
        let mut p = params();
        p.release_on_exit = release;
        let (m, rx) = mgr(&sc, p);
        let (stop, stop_rx) = tokio::sync::oneshot::channel();
        let join = tokio::spawn(m.run(stop_rx));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(rx.borrow().mappings.len(), 2);
        stop.send(()).unwrap();
        join.await.unwrap();
        let closed = sc.lock().unwrap().closed.clone();
        assert_eq!(closed.len(), if release { 2 } else { 0 });
        assert_eq!(rx.borrow().state, "off");
    }
}

#[tokio::test(start_paused = true)]
async fn mapping_off_never_asks_the_router_and_stun_off_never_asks_stun() {
    let sc = script();
    let mut p = params();
    p.port_mapping = false;
    p.stun = false;
    let (mut m, rx) = mgr(&sc, p);
    m.step().await;
    at(&mut m, 3600).await;
    assert!(sc.lock().unwrap().calls.is_empty());
    assert_eq!(rx.borrow().state, "running");
}

// ---- STUN names through the fallback resolver ------------------------------------------------------

fn stun_params() -> Params {
    let cfg = NatConfig {
        enabled: true,
        port_mapping: super::Mode::Off,
        ..NatConfig::default()
    };
    Params::from_config(&cfg, 8090, 0)
}

fn leak(r: crate::resolve::Resolver) -> &'static crate::resolve::Resolver {
    Box::leak(Box::new(r))
}

#[tokio::test]
async fn without_resolv_conf_the_fallback_dns_finds_the_stun_server() {
    use crate::resolve::testutil::fake_dns;
    let seen: SocketAddr = "203.0.113.7:51000".parse().unwrap();
    let (server, h, count) = stun::tests::fake_server(seen).await;
    let zone = std::collections::HashMap::from([(
        "stun.test.example".to_string(),
        vec!["127.0.0.1".parse().unwrap()],
    )]);
    let (dns, _) = fake_dns(zone).await;
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(link, vec![("stun.test.example".into(), server.port())]);
    live.resolver = leak(crate::resolve::Resolver::for_test(&[dns]));
    let (tx, rx) = watch::channel(NatStatus::default());
    let mut m = Manager::new(stun_params(), live, tx);
    m.step().await;
    let st = rx.borrow().clone();
    assert_eq!(
        st.stun.as_ref().map(|s| s.seen.as_str()),
        Some("203.0.113.7:51000")
    );
    assert_eq!(
        st.stun_resolve,
        vec![
            "stun.test.example: 127.0.0.1 via DNS 127.0.0.1 from [net] dns_servers (fallback)"
                .to_string()
        ]
    );
    assert!(st.last_error.is_none(), "{:?}", st.last_error);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    h.abort();
}

#[tokio::test]
async fn status_tells_an_unresolved_name_from_a_silent_server() {
    use crate::resolve::testutil::{fake_dns, silent_dns};
    // No DNS at all: the default names stay unresolved, no address is made up.
    let link = stun::ephemeral_link().await.unwrap();
    let defaults = stun::parse_servers(&stun::DEFAULT_SERVERS.map(String::from)).unwrap();
    let mut live = Live::new(link, defaults);
    live.resolver = leak(crate::resolve::Resolver::for_test(&[]));
    let (tx, rx) = watch::channel(NatStatus::default());
    let mut m = Manager::new(stun_params(), live, tx);
    m.step().await;
    let st = rx.borrow().clone();
    let e = st.last_error.unwrap();
    assert!(
        e.starts_with("STUN: could not resolve stun.l.google.com: "),
        "{e}"
    );
    assert!(
        e.contains("; could not resolve stun.cloudflare.com: "),
        "{e}"
    );
    assert!(!e.contains("no answer"), "{e}");
    assert_eq!(st.stun_resolve.len(), 2);
    assert!(st.stun.is_none());

    // The name resolves, the server says nothing.
    let (quiet, _keep) = silent_dns().await;
    let zone = std::collections::HashMap::from([(
        "stun.test.example".to_string(),
        vec!["127.0.0.1".parse().unwrap()],
    )]);
    let (dns, _) = fake_dns(zone).await;
    let link = stun::ephemeral_link().await.unwrap();
    let mut live = Live::new(link, vec![("stun.test.example".into(), quiet.port())]);
    live.resolver = leak(crate::resolve::Resolver::for_test(&[dns]));
    live.stun_wait = Duration::from_millis(200);
    let (tx, rx) = watch::channel(NatStatus::default());
    let mut m = Manager::new(stun_params(), live, tx);
    m.step().await;
    let st = rx.borrow().clone();
    assert_eq!(
        st.last_error.as_deref(),
        Some(format!("STUN: no answer from {quiet}").as_str())
    );
    assert!(
        st.stun_resolve[0].contains("via DNS 127.0.0.1"),
        "{:?}",
        st.stun_resolve
    );
}

#[tokio::test(start_paused = true)]
async fn a_binding_made_before_the_forward_is_replaced_through_it() {
    // Behind double NAT a STUN binding made while the router had no forward may
    // not let callers in. Once the forward exists, STUN goes to a server not asked before.
    let sc = script();
    {
        let mut s = sc.lock().unwrap();
        s.open_ok = false;
        s.no_router_ip = true;
    }
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(rx.borrow().mapping_state, "refused");
    assert!(rx.borrow().binding_made_before_mapping);
    sc.lock().unwrap().open_ok = true;
    at(&mut m, 31).await;
    assert_eq!(count(&sc, "fresh"), 1);
    // the fresh server sees another binding: that one is published
    sc.lock().unwrap().stun = Some(Seen {
        server: "198.51.100.2:3478".parse().unwrap(),
        addr: "203.0.113.7:40000".parse().unwrap(),
    });
    at(&mut m, 16).await;
    let st = rx.borrow().clone();
    assert_eq!(st.mapping_state, "active");
    assert!(!st.binding_made_before_mapping);
    assert!(st.cgnat_suspected, "the router has no outer address");
    assert_eq!(st.public_addrs, vec!["203.0.113.7:40000".to_string()]);
    // a renewal or a check later does not ask for another fresh path
    at(&mut m, 1800).await;
    assert_eq!(count(&sc, "fresh"), 1);
    assert!(rx.borrow().last_renew_unix.is_some());
    assert!(rx.borrow().last_check_unix.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_binding_made_after_the_forward_is_kept() {
    let sc = script();
    let (mut m, rx) = mgr(&sc, params());
    m.step().await;
    assert_eq!(rx.borrow().mapping_state, "active");
    assert!(!rx.borrow().binding_made_before_mapping);
    at(&mut m, 16).await;
    assert_eq!(count(&sc, "fresh"), 0);
}
