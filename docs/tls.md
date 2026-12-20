# HTTPS certificate and the local CA

unkvm serves HTTPS with a certificate generated beside `config.toml` (`tls-cert.pem`,
`tls-key.pem`). By default it is self-signed: browsers warn, and **Chrome and Safari do not
register a service worker on an origin whose certificate is not trusted** (clicking through the
warning is not enough). The web UI is an installable app with a service worker, so the owner
installs ONE certificate, the CA of this device, on each phone, tablet and computer. After that
the HTTPS certificate is trusted.

Without a CA nothing changes: the self-signed certificate keeps working as before.

## Files (beside `config.toml`)

| file | content | mode |
|---|---|---|
| `tls-ca-key.pem` | CA private key | 600 |
| `tls-ca.pem` | CA certificate (public) | 644 |
| `tls-key.pem` | HTTPS private key (kept if it exists) | 600 |
| `tls-cert.pem` | HTTPS certificate, signed by the CA | 644 |

Only `tls-ca.pem` is ever served. Nothing is written at run time; creating and renewing need a
writable disk. Setting `tls.cert` and `tls.key` in the config bypasses all of this (the CA
commands refuse then).

## 1. Create the CA (on the device, once)

The root filesystem is read-only. Remount it read-write, run the command, remount it read-only:

```
mount -o remount,rw /
unkvm tls init-ca                      # add --name kvm.example.lan --name 192.168.1.50 as needed
mount -o remount,ro /
```

(Use `--config PATH` if the config is not `/etc/unkvm/config.toml`. The commands work as the user
that owns the config directory, normally root.) Then restart the service.

The certificate covers, by default: the host name (and `<host>.local`), `unkvm`, `unkvm.local`,
`localhost`, `127.0.0.1`, `::1`, the address in `server.listen` if it is a specific one, the
address of the default route, plus `tls.names` from the config and every `--name`. Every name or
address you reach the device by must be in the list; the certificate is checked against the name
in the address bar. If the address of the device changes, run `unkvm tls renew --name NEWIP`
(see "Name constraints" below), or `init-ca --replace`.

**The existing HTTPS private key is kept.** If `tls-key.pem` exists, it is re-signed by the new
CA and the file is not touched. This matters: the remote dial-in identity (DTLS certificate,
fingerprint, gate key, see [remote.md](remote.md)) is derived from that key and stays the same.
A key is created only when there is none.

Options of `init-ca`: `--days N` (certificate validity, default 800, at most 824), `--ca-days N`
(default 3650), `--no-name-constraints`, `--replace` (new CA although one exists: every device
must install the new one, the old one stays trusted on devices until removed).

## 2. Install on devices

Open `https://<device>:<port>/ca.mobileconfig` (iPhone, iPad) or `/ca.crt` (everything else) in
the browser. Both are public (no login) and contain only the CA certificate. The first visit
shows a certificate warning, since the CA is not installed yet: accept it just to download.

### iPhone and iPad (Safari)

1. Open `/ca.mobileconfig`; Safari asks to allow downloading a configuration profile: Allow,
   then Close.
2. Settings: "Profile Downloaded" (or General > VPN & Device Management) > unkvm local CA >
   Install, passcode, Install. The profile is unsigned ("Not Signed"): that is expected.
3. **Settings > General > About > Certificate Trust Settings**, under "Enable full trust for
   root certificates" switch the unkvm CA on. Without this step the certificate is installed but
   not trusted for websites.
4. Open the https address again: no warning. Then **add the web app to the Home Screen from this
   trusted https address** (Share > Add to Home Screen). An app added before, from an untrusted
   page, has no service worker: remove it and add it again.

`/ca.crt` also works on iOS (Safari offers to install it as a profile), but the profile route
is the safer choice (a profile is what iOS installs certificates through); use it first.

### macOS

Download `/ca.crt` and open it (Keychain Access opens, add to "login" or "System"), then double
click the certificate > Trust > "When using this certificate: Always Trust" (or at least "Secure
Sockets Layer (SSL)": Always Trust), close and authenticate. Safari and Chrome use the keychain.
Alternative: `/ca.mobileconfig` opens System Settings > Profiles; install, then set the trust as
above.

### Chrome / desktop

Windows and macOS: Chrome uses the system store (install it there as above; on Windows import
into "Trusted Root Certification Authorities"). Linux: Chrome and Chromium use the NSS database,
`certutil -d sql:$HOME/.pki/nssdb -A -t "C,," -n unkvm-ca -i unkvm-ca.crt`, or Settings > Privacy
and security > Security > Manage certificates > Authorities > Import. Firefox: Settings >
Privacy & Security > View Certificates > Authorities > Import (trust for websites). Restart the
browser afterwards.

## 3. Renew

The HTTPS certificate lasts 800 days. Before it ends, on a writable disk:

```
mount -o remount,rw /
unkvm tls renew
mount -o remount,ro /
```

then restart. This signs the same key with the same CA again: nothing to do on the devices.
`unkvm tls renew --name X` changes the names (default: those of the current certificate).
The CA lasts ten years; when it ends, `unkvm tls init-ca --replace` and install it again.

Where to see the state:

* `unkvm doctor` and `unkvm tls status`: CA present or absent, expiry date, days left, whether
  the certificate chains to the CA for every name in it.
* `GET /api/tls` (login required): the same as JSON (`ca_present`, `leaf_not_after`,
  `days_left`, `chains_to_ca`, `names`, `warning`).
* The server logs a WARN at start when fewer than 30 days are left, when it has expired, or when
  it does not chain to the CA.

## 4. Remove

* iPhone/iPad: Settings > General > VPN & Device Management > unkvm local CA > Remove Profile.
* macOS: Keychain Access > find "unkvm local CA" > Delete.
* Chrome/Linux: `certutil -d sql:$HOME/.pki/nssdb -D -n unkvm-ca`; Windows: certmgr.msc.
* On the device: delete `tls-ca.pem` and `tls-ca-key.pem` (writable disk); the server then
  keeps using `tls-cert.pem` as it is until you delete `tls-cert.pem` too (a new self-signed one
  is made at the next start; the key `tls-key.pem` stays if you keep it, which keeps the remote
  identity).

## What the CA means for security

Whoever holds `tls-ca-key.pem` can issue certificates that every device trusting the CA accepts.
Without limits that is any website: a stolen CA key would let an attacker intercept all of that
device's HTTPS traffic. Therefore:

* The CA is **name constrained** by default (X.509 Name Constraints, critical): only the names
  and addresses of this device are permitted, so a leaked CA key cannot impersonate other
  sites on devices that enforce the constraint. Use `--no-name-constraints` only if some
  client cannot cope with them.
* Keep the CA key off the network: it is read only by `unkvm tls ...`, never by the server,
  and no route serves it. You can move `tls-ca-key.pem` to a safe place after `init-ca` and put
  it back only for `renew` (renew needs it).
* Install the CA only on devices that are yours.

## Requirements this follows, and what is checked

Verified against Apple's published text ([HT211025 "About upcoming TLS certificate changes"](
https://support.apple.com/en-us/103769) and [TLS server certificates requirements, 102028](
https://support.apple.com/en-us/102028)):

* Validity of a TLS server certificate: 825 days or fewer (certificates after 1 July 2019).
  The 398-day rule (certificates issued from 1 September 2020) **does not apply to certificates
  issued from user-added or administrator-added root CAs** (Apple, 102028), so the limit here is
  825 days; the default is 800 and the tool refuses more than 824 (one day is backdated).
* SAN must carry the DNS name; the CommonName is not used. IP addresses are put in the SAN as
  IP entries.
* ExtendedKeyUsage with `id-kp-serverAuth`.
* RSA keys at least 2048 bits (not relevant: the keys are ECDSA P-256); SHA-2 signatures, no
  SHA-1 (all certificates are signed with ECDSA and SHA-256).
* iOS: Settings > General > About > Certificate Trust Settings > "Enable full trust for root
  certificates" (Apple, 102390).

Assumed, not found in a page I could fetch, and not tried on a device: that iOS, macOS and Chrome
accept a name-constrained user-installed root with IP address constraints (webpki, which the
tests use, does; BoringSSL and Apple's verifier implement RFC 5280 name constraints). If a device
refuses the connection after installing the CA, make a CA without them
(`unkvm tls init-ca --replace --no-name-constraints`) and say so. Also assumed: that Safari
offers to install `/ca.crt` as well as `/ca.mobileconfig`.

Tests (`cargo test localca`) parse the generated certificates and check each property above,
verify the chain with rustls/webpki for every name, and check that the key file survives
`init-ca` and `renew` byte for byte.
