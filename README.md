# dd-ferryman

Local DNS + HTTPS for `.test` domains on macOS.

dd-ferryman runs two servers — a **DNS server** on UDP and an **HTTPS server** on TCP — so that any `.test` domain resolves to your machine and gets a trusted TLS certificate automatically. The DNS server makes the domain work; the HTTPS server terminates TLS and proxies to your app.

## Installation

```bash
brew install yizyace/dd-ferryman/dd-ferryman
```

Use the full name, as shown here. It tells Homebrew that you trust this formula. Since version 6, Homebrew refuses formulae from other taps without that.

## Quick Start

```bash
# Once per Mac: sets everything up and starts both servers
sudo dd-ferryman install

# Register your app
dd-ferryman link --port 3000 --name myapp
# Now visit https://myapp.test
```

That was the only `sudo`. From now on dd-ferryman runs as you, starts when you log in, and restarts if it crashes.

## Commands

| Command | What it does |
|---------|--------------|
| `dd-ferryman status` | Says whether dd-ferryman is running, and what to do if it is not. Exits with 0 if it is running and with 1 if not. Changes nothing. |
| `dd-ferryman start` | Makes sure it is running. Fine to call at any time, also from scripts and agents: it succeeds if dd-ferryman is already up, and never asks for a password. |
| `dd-ferryman stop` | Stops it until you run `start` or log in again. |
| `dd-ferryman install` | Restarts it with the version that is installed now. If you had disabled the service with `launchctl`, this enables it again. |
| `sudo dd-ferryman uninstall` | Removes the service, the certificate authority, `/etc/resolver/test` and your linked apps. macOS may ask for your password in a window before it stops trusting the certificate, which stays in the system keychain without any effect. Run this before `brew uninstall`. |

To see the log live in your terminal, run `dd-ferryman stop` and then `dd-ferryman start --foreground`.

### Upgrading

```bash
brew upgrade yizyace/dd-ferryman/dd-ferryman
dd-ferryman install
```

**From 0.1.x**, run `sudo dd-ferryman install` this one time. It replaces the old daemon, which ran as root. Your certificate authority and linked apps stay as they are. If a browser is connected at that moment, it can take a minute, because macOS holds on to port 443 for that long.

## Troubleshooting

`dd-ferryman status` never needs `sudo`. Neither does anything else in this table, except the one-time setup.

| You see | What it means | What to do |
|---------|---------------|------------|
| `dd-ferryman is not running` | It was stopped, or has not been started yet. | `dd-ferryman start` |
| The same after every login | It is switched off in System Settings > General > Login Items & Extensions. That also stops it at once. | Switch it on there. `dd-ferryman start` works as well, but only until you log out. |
| `still needs its one-time setup` | Something only root can set up is missing. | `sudo dd-ferryman install`, with someone there to type the password |
| `an older version that runs as root` | 0.1.x is still running. It works, but may not come back after a restart of your Mac. | `sudo dd-ferryman install` before that |
| `Cannot tell whether dd-ferryman is running: this shell is not allowed to use the network` | Your shell is in a sandbox. This says nothing about dd-ferryman. | Run the command outside the sandbox |
| `Cannot tell whether dd-ferryman is running: another program, such as puma-dev, …` | That program has the DNS port. | Stop it, then `dd-ferryman start` |
| A page saying that nothing is listening on your app's port | dd-ferryman works. Your app is not running. | Start your app |
| A page saying that no app is linked | dd-ferryman works. It does not know this name. | `dd-ferryman link` |
| A page saying that the port is not set | dd-ferryman works. The linked folder has no `.dd-ferryman` file, or no port number in it. Or macOS does not let dd-ferryman read it, because it is in Documents, Desktop or Downloads. | `echo 3000 > .dd-ferryman` in that folder. For a protected folder, use [port mode](#port-mode---port). |
| A page saying that it is not allowed to connect, or to look up an app | dd-ferryman was started from a sandbox, so it is confined as well. | `dd-ferryman install` in a normal terminal |
| `Waiting for another dd-ferryman command to finish` | Commands that start or stop it take turns. If this takes longer than a minute or two, the other one is stuck. | Find it with `pgrep -fl 'dd-ferryman [a-z]*$'`, which leaves out dd-ferryman itself |

## Registering Apps

Use `dd-ferryman link` to register an app and `dd-ferryman unlink` to remove it. There are two modes:

### Port mode (`--port`)

Writes a static port number to `~/.dd-ferryman/apps/<name>`. This is the simplest option — just tell dd-ferryman which port your app listens on:

```bash
dd-ferryman link --port 3000              # name defaults to current directory name
dd-ferryman link --port 3000 --name api   # explicit name → api.test
```

### Symlink mode (default)

Creates a symlink from `~/.dd-ferryman/apps/<name>` to your project directory. The project must contain a `.dd-ferryman` file with the port number. This way the port can change without re-linking:

```bash
echo 3000 > .dd-ferryman
dd-ferryman link                          # symlinks current dir, name defaults to dir name
dd-ferryman link /path/to/project         # symlinks a specific directory
dd-ferryman link --name frontend          # explicit name → frontend.test
```

### Unlinking

```bash
dd-ferryman unlink myapp                  # removes myapp.test (works for both modes)
```

**Which mode to pick?** Port mode is simpler — one command and you're done. Symlink mode is useful when the port lives in version control (the `.dd-ferryman` file), so every contributor gets the same setup after running `link` once and the port can change without re-linking.

## What `install` Sets Up

1. A local CA certificate in `~/.dd-ferryman/ca/`
2. Trust for that CA in the macOS system keychain
3. `/etc/resolver/test`, so `.test` domains resolve to `127.0.0.1`. If another tool put a file there, it is replaced, and `install` shows you what it said.
4. A launchd service for your user, in `~/Library/LaunchAgents/com.dd-ferryman.plist`

Only 2 and 3 need root. Running it again keeps what is already there.

## How It Works

Three pieces work together to make `anything.test` resolve, get a trusted certificate, and reach your app. Two of these are servers that dd-ferryman runs simultaneously:

### 1. DNS server (UDP 127.0.0.1:9253) — redirect `.test` to localhost

macOS has a built-in mechanism for per-domain DNS: any file in `/etc/resolver/` named after a TLD overrides how that TLD is resolved. The file `/etc/resolver/test` tells macOS "for any `.test` domain, ask the DNS server at `127.0.0.1:9253` instead of the default resolver." dd-ferryman runs that DNS server and answers with `127.0.0.1`. The result: `myapp.test`, `api.test`, any `*.test` address all point to your machine — no `/etc/hosts` editing, no `dnsmasq`.

This is a UDP server because DNS uses UDP by default. It only listens on `127.0.0.1` (loopback) since it only needs to serve the local machine.

### 2. HTTPS server (TCP 0.0.0.0:443) — TLS + reverse proxy

This is a TCP server because HTTPS runs over TCP. It handles two jobs:

**TLS termination.** During setup, dd-ferryman creates a local Certificate Authority (CA) and adds it to your macOS keychain. When a browser connects to `myapp.test:443`, dd-ferryman generates a certificate for `myapp.test` on the fly, signed by that CA. Because your system already trusts the CA, the browser trusts the certificate — no warnings, no self-signed cert hacks.

**Reverse proxying.** The server reads the `Host` header from the incoming request (e.g. `myapp.test`), looks up `~/.dd-ferryman/apps/myapp` for a port number, and forwards the request to `http://127.0.0.1:<port>`. Your app just needs to listen on HTTP — dd-ferryman handles TLS termination. WebSockets pass through as well, at `wss://myapp.test`.

### Why two servers?

DNS and HTTPS are fundamentally different protocols — DNS uses UDP datagrams while HTTPS uses TCP streams. They also serve different roles: the DNS server makes `.test` domains resolve to `127.0.0.1`, and the HTTPS server handles what happens when a browser connects to that address on port 443. Both must run for the full flow to work.

### Request flow

```
Browser requests https://myapp.test
        │
        ▼
macOS resolver ──▶ dd-ferryman DNS (127.0.0.1:9253)
                         │
                   resolves to 127.0.0.1
                         │
                         ▼
              dd-ferryman HTTPS (:443)
              ├─ generates TLS cert for myapp.test
              └─ proxies to http://127.0.0.1:<port>
                         │
                         ▼
                Your app (HTTP)
```

## Directory Layout

All state lives in `~/.dd-ferryman/`:

```
~/.dd-ferryman/
├── ca/
│   ├── ca.crt          # Local CA certificate (PEM)
│   └── ca.key          # CA private key (PEM, mode 0600)
├── apps/
│   ├── myapp            # Port file (contains "3000")
│   └── frontend -> /path/to/project  # Symlink to project dir
└── ferryman.log        # Daemon stdout/stderr (append-only)
```

| Path | Purpose |
|------|---------|
| `ca/ca.crt` | Self-signed root CA certificate. Trusted in the macOS system keychain during setup. Used to sign per-domain leaf certificates at runtime. |
| `ca/ca.key` | CA private key. Restricted to owner-only read/write (`0600`). Used to sign leaf certificates on the fly. |
| `apps/<name>` | One file per app. The filename is the subdomain (e.g. `myapp` for `myapp.test`). Created by `dd-ferryman link` — either a plain text file containing a port number (port mode) or a symlink to a project directory (symlink mode). You can also create port files manually: `echo 3000 > ~/.dd-ferryman/apps/myapp`. |
| `ferryman.log` | Captured stdout/stderr from the background daemon. Appended to across restarts. |

The `ca/` and `apps/` directories are created during setup, and `ferryman.log` when the daemon starts.

## Why `sudo`?

Only `install` on a new Mac and `uninstall` need it, because they change things that belong to the whole system: the certificates macOS trusts, and `/etc/resolver/`.

Port 443 does not need it. macOS lets every user bind ports below 1024, as long as it is on all interfaces (`0.0.0.0`).

Because the daemon runs as you, programs you run can read the CA's private key, `~/.dd-ferryman/ca/ca.key`. [mkcert](https://github.com/FiloSottile/mkcert) works the same way. Never share that file: with it, someone could impersonate any website to your Mac.

## Requirements

- macOS
