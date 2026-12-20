# Security policy

## Supported versions

Only the latest release receives security fixes. Please update before reporting, if you can.

## Reporting a vulnerability

Do not open a public issue. Use GitHub's private vulnerability reporting: on the repository page
open **Security > Advisories > Report a vulnerability**. Include the version (`unkvm --version`),
what you did, what you expected and what happened. Do not include passwords, keys, certificates
or public IP addresses.

You will get an answer as soon as the maintainer can; this is a one-person project, so please be patient.

## Scope notes

- **First run:** until a password is set, the first person to open the web page sets it. There is
  no setup token. This is a known, deliberate design choice: set the password immediately and do
  the first start on a trusted network. Reports about this behaviour alone are not vulnerabilities.
- **Remote dial-in** ([docs/remote.md](docs/remote.md)) is off by default. When on, the device's
  WebRTC port accepts connections from the internet and the page requires the same password.
  Weaknesses in the gate, the tunnel or the login are in scope.
- **Local CA** ([docs/tls.md](docs/tls.md)): the CA key stays on the device
  (`tls-ca-key.pem`, mode 600); only the CA certificate is served. Anyone who can read the key can
  issue certificates your devices trust, so install the CA only on devices you own.
- **Link:** the link key lets a helper act as the target's keyboard and mouse. Treat it like a password.
- Anyone with the password controls the target computer's keyboard, mouse and screen. That is the
  purpose of the product.
