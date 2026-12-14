<p align="center"><img src="app-icon.svg" width="96" alt=""></p>

<h1 align="center">Pinhole</h1>

<p align="center">Share any TCP or UDP port (or both at once) with someone else, peer-to-peer and end-to-end encrypted, without opening a port on your router.</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/details-dark.png">
    <img src="docs/screenshots/details-light.png" width="820" alt="Pinhole sharing a game server on TCP and UDP port 25565: one joiner connected over a direct P2P path, with the details panel showing live traffic">
  </picture>
</p>

Built with [iroh](https://iroh.computer) (QUIC + hole punching), [Tauri 2](https://tauri.app), React and [shadcn/ui](https://ui.shadcn.com). In English and French.

## Usage

**Host**: *Share* → enter the port of your server (game, website, database…) → *Create share code* → send the `ph1_…` code.

**Joiner**: *Join* → paste the code → *Connect* → in your app, connect to `localhost:<port>`.

- **One joiner at a time** by default (up to 16, reset to 1 for each new share). If someone with the code is turned away because the share is full, the host is warned: the code has leaked, so stop the share and create a new one.
- **Dropped connections** are retried automatically for 5 minutes. When a connection fails, the card says why and what to try.
- **Closing the window** asks whether to keep running in the system tray or quit (which stops every tunnel). Right-click the tray icon to quit later. The choice can be remembered (⚙ *Settings*).
- **Notifications**: the host gets a system notification when a joiner connects, leaves, or is turned away because the share is full, unless Pinhole's window has the focus. Repeats on the same share are grouped, one notification a minute at most for each kind. They can be turned off in ⚙ *Settings*.
- **Your own relay** (optional): ⚙ *Settings* → *My own relay*, e.g. `https://relay.example.com`. The share code carries the host's relay, so both sides don't need the same setting. A joiner is asked to confirm a relay that isn't n0's the first time.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/list-dark.png">
    <img src="docs/screenshots/list-light.png" width="300" alt="The compact window: the share form, then one card per tunnel with its share code or local address">
  </picture>
</p>

## How it works

![How Pinhole works: share code, introduction through the relay, direct path, proof of the code, forwarding](docs/how-it-works.svg)

A simpler version, in six scenes: [docs/how-it-works-scenes.svg](docs/how-it-works-scenes.svg).

- **The share code** holds the host's public key, its relay URL, the protocol (TCP, UDP, or both on the same port), the port and a 16-byte secret token. No IP address: if no relay is reachable, sharing fails instead. Each share gets a new key and token, so stopping it kills the code.
- **Proof of the code**: as soon as it connects, through the relay, the joiner sends a proof made from the token and this connection's encryption secret. It reveals nothing about the token and is useless on any other connection. The host drops a connection without a valid proof within 5 s. The token itself is never sent.
- **Direct only**: the relay just introduces the two PCs. Apart from the proof, nothing is sent until hole punching opens a direct path (20 s at most). The host then gives the joiner a place or answers that the share is full; a joiner that reconnects keeps its place. If iroh later moves the connection to the relay, it is closed and the joiner reconnects.
- **Kick and ban**: from *Details*, the host can remove one joiner without stopping the share. Either way the joiner is told and doesn't reconnect on its own. A kicked joiner can join again with the code; a banned one is refused until the share stops. A joiner's key is derived from a secret kept on its PC and the host's key, so it stays the same when joining the same share again (a ban holds) but differs for every share (hosts can't tell they have a joiner in common). Deleting Pinhole's data gets around a ban: only stopping the share kills the code.
- **Forwarding**: each TCP connection becomes a QUIC stream; each UDP packet a QUIC datagram tagged with its local client. A datagram holds only ~1150 bytes, because it must fit every path of the connection, the relay's standby path included. Bigger UDP packets (common in games) are split into several datagrams and put back together on the other side. A TCP + UDP share carries both over the same connection.
- **The relay** carries about 50 KB to introduce the PCs, then a keepalive every 5 s on a standby path that Pinhole never uses. It sees both keys, both IP addresses and packet sizes, never the code, the token or your data (the proof is encrypted end to end).
- **Servers contacted**: the relays only. The host and the joiner each use their own (n0's by default, or the one in *Settings*), and the joiner also contacts the host's relay from the code. Nothing is published to or looked up in a DNS service such as n0's `dns.iroh.link`: the code already carries what the joiner needs. So with your own relay on both sides, no n0 server is contacted.

## Security

- Only the code's holder can connect: the host's key pins the encrypted connection (the relay can't read or impersonate it) and the proof of the token gates every forwarded byte.
- The joiner listens on `127.0.0.1` only; the host only forwards to its own loopback.
- Joining fails if another program already uses the local port on any address (`0.0.0.0`, IPv6), since that program could answer `localhost:<port>` in place of the tunnel. On Windows the port also stays reserved while the tunnel runs, so a program started later can't take it.
- No port is opened on the router: iroh's automatic port mapping (UPnP, NAT-PMP, PCP) is turned off on both sides, so a running Pinhole doesn't make the PC reachable from the internet. Hole punching needs no help from the router.
- Before connecting, the joiner confirms any address in the code other than n0's relays, its own relay or a relay it trusted earlier. It's usually the host's own relay, but a hand-made code could point anywhere, such as a device on the joiner's network. *Don't ask again* adds the relay to a trusted list, which ⚙ *Settings* shows and lets you edit; raw IP addresses (never in a code made by Pinhole) are always confirmed.
- Per share: 8 connections in setup (one per IP address or joiner), 128 TCP connections and 64 UDP flows per joiner.
- The web view is locked down: a strict Content Security Policy (bundled code only, no remote content, no `eval`) and a Tauri capability limited to the app's own commands, its window size and showing notifications. Inputs are validated again in Rust, and text from the other side is never displayed, except the addresses in a share code, shown as plain text when they need confirming (see above).

## Known limitations

- Both sides need Pinhole 0.3 or later: 0.3 checks a proof of the code before hole punching, and older versions can't connect to it.
- TCP + UDP only covers the same port number for both. An app that uses different TCP and UDP ports needs one share per port.
- A split UDP packet is lost if any of its pieces is, so big packets suffer more on a lossy network.
- While a place is free, anyone with the code can take it: stop the share when you're done. On the joiner's PC, any program can use the local port.
- The shared service must listen on `127.0.0.1` or `0.0.0.0` (TCP also works on `::1`).
- Game server lists (a launcher's LAN tab) won't show a shared server: they find servers by broadcasting on the local network, and the joiner's port only listens on `127.0.0.1`, so the broadcast never reaches it. Some launchers also refuse `127.0.0.1` as a direct-connect address. Connect from the game itself to `localhost:<port>`, often through a launch option such as `-connect`. Listening on the local network would fix this, but then anyone on the joiner's network (housemates, public Wi-Fi…) could use the tunnel without the code, so Pinhole doesn't offer it for now.
- Someone who finds the host's IP and port can't get in without the code. Without it, a connection holds one of the 8 setup slots for 5 s at most (one slot per IP address, per /64 block for IPv6), so keeping them all busy takes a steady stream of new connections. A joiner refused meanwhile keeps retrying for up to 5 minutes.
- A PC can join a given share only once at a time: both tunnels would use the same key. Stop the first tunnel to join again.
- On a few strict networks, hole punching only succeeds when the router opens a port for it. Since Pinhole doesn't ask the router to, those pairs fail with *no direct path*.
- iroh can't forbid the relay outright: packets in flight when the watchdog closes a connection may cross it, still encrypted.
- On Windows, notifications need the installed app: Windows drops them from a `pinhole.exe` started directly, without an error.
- n0's default relays are free but rate limited. For heavier use, [run your own](https://docs.iroh.computer/add-a-relay) (`iroh-relay`) or use [managed relays](https://docs.iroh.computer/iroh-services/relays/managed).

## Development

Needs Node.js 20.19+, Rust 1.88+ and the [Tauri prerequisites](https://tauri.app/start/prerequisites/).

```bash
npm install
npm run tauri dev       # app with hot reload
npm run tauri build     # installers in src-tauri/target/release/bundle
```

Checks, from `src-tauri/`:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

- `cargo audit` (from `src-tauri/`) and `npm audit` run on every push and weekly (`.github/workflows/audit.yml`). To fix an advisory, update only the affected crate with `cargo update -p <crate>`: a bare `cargo update` keeps to Rust 1.88 and can downgrade Tauri.

- `PINHOLE_FORCE_RELAY=1 npm run tauri dev` simulates a network that blocks P2P (debug builds only; in PowerShell, set `$env:PINHOLE_FORCE_RELAY=1` first).
- Screenshots come from a demo mode (`src/demo.ts`, dev server only): run `npm run dev -- --port 1431`, then `npm run screenshots`.
- To add a language, copy `src/locales/en.json` to `<code>.json` and translate it; it shows up in the language picker.

```
src/                 React UI (api.ts mirrors the Rust commands, locales/ holds translations)
src-tauri/src/
  tunnel.rs          networking: share, join, direct-only policy, errors (+ tunnel/tests.rs)
  tray.rs            closing the window, tray icon, quitting
  lib.rs             Tauri commands and setup
src-tauri/capabilities/default.json   what the web view may call
docs/                diagram and screenshots
scripts/             screenshot capture
```

## License

[MIT](LICENSE). Bundled fonts keep their own licenses: see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
