# NAT traversal (`[nat]`)

For viewers on the internet, the router has to deliver UDP on the WebRTC port (default
8090) to this device. With `[nat] enabled = true` unkvm does that itself, with no setting
on the router, and keeps it that way. Off by default: while `enabled = false` no packet
goes to the router or to any STUN server.

```toml
[nat]
enabled = true
```

The module also runs while remote access is on (remote dial-in, `docs/remote.md`: `[remote]
enabled = true` at start, or the switch in Settings > Remote access at run time), because that
needs a way in from outside; `[nat] enabled` need not be set then. Switching remote access off
stops the module (`src/nat/control.rs`): the router mapping is removed exactly as on a clean
shutdown (`release_on_exit`), the published public addresses are cleared, and nothing more is
sent to the router or to STUN servers; with `[nat] enabled = true` it keeps running. `port_mapping`
and `stun` can also be changed at run time (`PUT /api/remote/settings`): the module restarts with
them. To use remote access with a manual forward only, set `port_mapping = "off"` and `stun =
"off"` (and list the address in `remote.public_address`). With both off, nothing runs.

Other keys: `port_mapping` and `stun` (`"auto"` or `"off"`), `stun_servers`
(`["host:port", ...]`), `lease_secs` (3600), `stun_interval_secs` (15),
`check_interval_secs` (300), `retry_secs` (300), `release_on_exit` (true).
`unkvm config --print-default` shows them.

## What it does

0. **The gateway** is the one the kernel sends internet traffic through, found without sending
   anything: first the kernel's own route lookup toward the internet (`ip route get`, rtnetlink:
   policy rules and every table count), then a default route with a gateway in any routing table
   (`ip route show table all`; the one on the interface that carries the internet source address
   first, then the main table's), then `/proc/net/route` (main table only). Android needs the
   first two: it routes by policy, one table per network, and the main table has no default
   route (on an Android phone: `default via 192.168.1.1 dev eth0 table 200`). The address toward
   the gateway (the route's source address, as the WebRTC socket's STUN leaves from it) is the
   internal client of the mapping. The SSDP search leaves from that address, multicast on its
   interface and also unicast to the gateway's port 1900, which works with no multicast route.
1. **Port mapping** on that gateway, in this order, the next one only when the
   previous did not map the port: UPnP IGD (SSDP, then SOAP `AddPortMapping`), NAT-PMP
   (RFC 6886), PCP (RFC 6887). It maps `webrtc.udp_port` and, when `webrtc.tcp_port` is not
   0, the ICE-TCP port. Only the gateway is believed: SSDP answers, description and control
   URLs from any other address are ignored.
2. **The same external port every time.** The external port asked for is the internal
   port. If the router gives another one (port taken, or it insists), that port is kept,
   reported, and asked for again on every renewal and re-creation.
3. **Renewal** at half the lease (3600 s lease, so every 30 min). A failed renewal is
   retried after 10 s and 20 s; a third failure means the mapping is gone and it is made
   again at once, for the same port.
4. **Loss detection**: every `check_interval_secs` UPnP asks the router for the entry (gone,
   or pointing at another host: lost); NAT-PMP and PCP read the router's epoch, which goes
   back when it restarts (RFC 6886 section 3.3). A check nobody answers falls back to a
   renewal.
5. **Router quirks**: UPnP error 725 (only permanent leases) gets a permanent mapping, which
   unkvm removes itself; 718/724/727/728 (conflict) first check whether the entry is already
   ours, then try up to four other high ports; PCP "cannot provide external port" lets the
   router choose.
6. **Network change**: a new gateway or LAN address drops the mapping (nothing is
   sent to the old router) and asks the new router before STUN.
7. **Refused or silent router**: tried again after 30 s, 60 s, 120 s ... up to
   `retry_secs`.
8. **STUN** every `stun_interval_secs` (15 s): the public address as a server sees it. The
   server that answered last is asked alone; all are asked when it fails. The request is
   sent from the WebRTC UDP socket, so the answer shows the real binding and the traffic
   keeps the router's UDP binding alive (routers forget idle UDP bindings after 30 s or
   more). Only public addresses are accepted. A binding first seen while the router had no
   forward (`binding_made_before_mapping`) is replaced once the forward exists: STUN then asks
   servers it has not asked before, so the next binding is made through the forward (behind
   double NAT a binding made before the forward may not let callers in).
9. **Clean stop**: the mapping is removed from the router, unless
   `release_on_exit = false`. Nothing is stored on disk, so a crash leaves the mapping to its
   lease (an hour); the next start asks for the same external port and takes the entry over.

Status: `GET /api/nat/status` (login needed; always the module running now, `state: "off"` while
stopped) and `unkvm doctor` (from the config file). Fields: `gateway`, `gateway_found_by`
(`"route lookup toward the internet (table 200, eth0)"`, `"default route in table 200, eth0"`,
`"default route in the main table (/proc/net/route)"`), `lan_ip`, `mapping_state` (`off`,
`no gateway`, `asking`, `active`, `refused`, `lost`), `method`, `mappings` (with
`external_port` and `expires_unix`), `last_renew_unix`, `last_check_unix`, `router_ip`, `stun`,
`public_addrs` (`ip:port` a viewer dials), `cgnat_suspected` (another NAT in front),
`binding_made_before_mapping`, `note`, `last_error`, `address_changes`, `mapping_losses`,
`stun_shared_socket`, `stun_resolve`. The log has a line for the gateway and how it was found,
each mapping made, renewal trouble, losses, and every change of the public address list.

The doctor prints the gateway and how it was found, this device's address toward it, whether
UPnP, NAT-PMP and PCP answer, and, read only, what the router's UPnP table holds for the WebRTC
ports (`router port UDP 18090: forwarded to 192.168.1.20:18090, 3392 s of the lease left (this
device: active)`): the mapping the running service holds, without logging in.

STUN server names are looked up through `src/resolve/` (system resolver, then the fallback
DNS client: `[net] dns_servers`, the OS's `net.dns1`..`net.dns4`, the default gateway; see
docs/config.md, `[net]`). `stun_resolve` has one line per name from the last round:
`"stun.l.google.com: 74.125.250.129 via system resolver"`, `"... via DNS 10.0.0.1 from
net.dns1 (fallback)"`, or `"could not resolve stun.l.google.com: <why, per server>"`.
`last_error` keeps the two failures apart: `"STUN: could not resolve <name>: <why>"` when no
name gave an address (nothing is sent; there are no built-in server addresses), `"STUN: no
answer from <ip:port>, ..."` when addresses were asked and none answered. The doctor prints
the same lines (`STUN: <name>: ... via ...`, `STUN: could not resolve ...`, `STUN: no answer
from ...`), and the log has a line whenever a name's outcome changes.

## When the router has no UPnP, NAT-PMP or PCP

If the doctor says no protocol answers (or UPnP is switched off on the router), forward
the **UDP** port (and the TCP one, if you use ICE-TCP) by hand to this device, whose address
should be fixed (DHCP reservation). Use the same number outside as inside, and set
`webrtc.external_addresses` to the public IP or a dynamic-DNS name. Without any mapping,
STUN alone still works when the router keeps one external port per internal port (most home
routers), because the STUN requests come from the WebRTC port and keep that binding open.

## CGNAT and double NAT

Many mobile and some fibre/cable providers put the whole street behind one public
address (carrier-grade NAT), and some homes have a second router in front of the first.
The router's own outer address is then private (10.x, 192.168.x, 100.64.x/10), different
from the address STUN sees, or not known at all while the router does hold the forward
(MiniUPnPd answers `GetExternalIPAddress` with an empty address when its WAN address is
private, and NAT-PMP with result 3, "network failure"; some routers do both). unkvm
reports this as `cgnat_suspected` with a note.

The forward on your router is then half the way. The other half is the provider's binding
that the STUN keep-alive from the WebRTC socket holds open every 15 s: that `ip:port`, as
STUN sees it, is the address published (`public_addrs`, the endpoint record's public
candidate); the router's own port is not, since nobody outside can reach it. Whether the
provider lets callers in on that binding depends on the provider: some do while the port is
kept busy (on the network unkvm was tried on, yes: the outer port stays the same
while the keep-alive runs, and a new one comes after ten minutes or more of silence), some
never do; ask the provider for a public IP, or use a VPN then. When the outer port moves,
the page has to fetch the record again (on the home network or VPN): nothing pushes the new
address.

## Privacy

With `enabled = true` and `stun = "auto"` the device sends one small UDP packet (20
bytes) every 15 s to one public STUN server: by default `stun.l.google.com:19302` or
`stun.cloudflare.com:3478`, whichever answered last (both when it fails). The server sees
this network's public IP and port, nothing else. Set `stun_servers` to your own
server, or `stun = "off"`, to avoid them. Names are looked up once per ten minutes (a name that failed: after a minute). The
router receives UPnP/NAT-PMP/PCP traffic on the local network only. With
`enabled = false` none of this happens.

## How it is wired

STUN requests leave from the WebRTC UDP socket through the engine's raw seam
(`WebRtc::raw_udp()`, `nat::link_from_raw_udp`): the NAT module's `StunLink` sends
`(dest, bytes)` through `RawUdp::send` and gets the STUN responses that match no session
from `RawUdp::rx` (`StunEngineEnd::offer`). The status is also published into
`AppState.public_addrs`: source `"stun"` is the binding of the WebRTC socket, source
`"portmap"` the forwarded ports on the router's public address (nothing when CGNAT is
suspected). `/api/remote/endpoint` and WebRTC answers read them. Without an engine (no video
pipeline), STUN uses a separate socket (public IP only, `stun_shared_socket` false).
