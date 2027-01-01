# wlcast-server

Linux Wayland / XWayland / X11 rootless multi-window streaming server for [wlcast](https://github.com/wlcast/wlcast).

## Ecosystem

| Repository | Role |
|---|---|
| [`wlcast/wlcast`](https://github.com/wlcast/wlcast) | Core protocol, atlas packer, `iroh` / WebRTC transport, client engine & UniFFI SDK |
| [`wlcast/wlcast-server`](https://github.com/wlcast/wlcast-server) | **This repo** — Linux server (`wlcast-server`), Dockerfiles & deployment helpers |
| [`wlcast/wlcast-client`](https://github.com/wlcast/wlcast-client) | Cross-platform desktop client (`wlcast` CLI, winit / wgpu / softbuffer) |
| [`wlcast/wlcast.github.io`](https://wlcast.github.io/) | Project website & interactive architecture demo |

## Quick Start

```bash
# Built-in animated demo (WebRTC)
cargo run --release -- --demo --listen 0.0.0.0:9000 --advertise 127.0.0.1

# Headless Wayland + lazy XWayland with both WebRTC and iroh QUIC P2P/Relay
cargo run --release -- --wayland --iroh --token secret

# Zero-port-forward iroh-only mode (prints a wlcast-iroh:... ticket)
cargo run --release -- --wayland --iroh-only --token secret --iroh-key ~/.config/wlcast/iroh.key

# Existing X11 display forwarding
cargo run --release -- --x11 :0 --listen 0.0.0.0:9000
```

## License

MIT
