<p align="center"><img src="../docs/assets/builder-mark.svg" width="72" alt="Builder logo"></p>
<h1 align="center">Builder Remote</h1>
<p align="center">Access your local Builder agent from any browser. The gateway only relays UI traffic—your code, credentials, conversations, and tools stay on your machine.</p>

![Builder remote interface](../docs/design/refinement/browser.png)

## Pick your setup

| Goal | Jump to |
| --- | --- |
| Browser on the same computer (no Docker) | [Local mode](#local-mode-no-docker) |
| Access through your own reverse proxy or tunnel | [Gateway quick start](#gateway-quick-start) |
| Pangolin / Newt container discovery | [Pangolin/Newt recipe](#pangolinnewt-recipe) |
| Keep host online after logout on Linux | [Linux host service](#keep-the-host-online-on-linux) |
| Full API, proxy contract, and security details | [Remote control reference](../docs/REMOTE_CONTROL.md) |

## Local mode (no Docker)

```sh
builder -C /path/to/project remote
```

Open `http://127.0.0.1:7432` and paste the token from the file path printed in the terminal. Binds to loopback by default.

## Gateway quick start

Works behind Caddy, Nginx, Traefik, HAProxy, Pangolin/Newt, or any HTTPS tunnel supporting WebSockets and an identity header.

```text
browser ──HTTPS──▶ your proxy / tunnel ──▶ Builder Gateway
                                              ▲
                                              │ outbound WSS
                                              │
                                      Builder on your computer
```

Prerequisites: [Builder installed](../README.md#install) on your host, Docker Compose on the gateway host, and an HTTPS URL.

### 1. Start the gateway

From `remote/`:

```sh
cp .env.example .env
```

```dotenv
BUILDER_GATEWAY_ORIGIN=https://builder.example.com
BUILDER_GATEWAY_AUTH_HEADER=X-Authenticated-User
COMPOSE_FILE=compose.yaml
```

```sh
docker compose up -d
docker compose ps builder-gateway
```

Point your proxy at `http://127.0.0.1:8080` (or attach to the proxy's Docker network via `proxy-network.yaml`). Keep port `8080` private.

Your proxy must:
- Terminate HTTPS and forward WebSocket upgrades.
- Authenticate browser routes and set `BUILDER_GATEWAY_AUTH_HEADER` to a stable user ID (replacing any client-supplied value).
- Exempt `/api/gateway/connect` from interactive login (Builder authenticates it with a pairing code or saved device key).

### 2. Pair your computer

Open `https://builder.example.com`, sign in, and click **Generate connect command**. Run it in your workspace root:

```sh
cd /path/to/project
builder remote connect https://builder.example.com --code CODE_FROM_DASHBOARD
```

Codes expire after 10 minutes. After pairing, future starts use the saved device credential:

```sh
builder -C /path/to/project remote connect https://builder.example.com
```

## Pangolin/Newt recipe

Add `BUILDER_GATEWAY_ORIGIN` and `BUILDER_DOMAIN` to your Newt Compose stack's `.env`, then run:

```sh
docker compose \
  -f compose.yml \
  -f /path/to/builder/remote/compose.yaml \
  -f /path/to/builder/remote/pangolin-labels.yaml \
  up -d builder-gateway
```

Newt reaches `builder-gateway:8080` on the shared Compose network with SSO enabled and `/api/gateway/connect` exempted.

To build locally instead of pulling GHCR:

```sh
docker compose -f compose.yaml -f compose.build.yaml build builder-gateway
```

## Keep the host online on Linux

Pairs the host and installs a systemd user service (no `sudo` needed):

```sh
remote/install-host-service.sh \
  --gateway https://builder.example.com \
  --code CODE_FROM_DASHBOARD \
  --workspace /path/to/project
```

```sh
systemctl --user status builder-remote
journalctl --user -u builder-remote -f
systemctl --user restart builder-remote
```

Put model-profile env vars in `~/.config/builder/remote.env` and restart. Enable lingering (`loginctl enable-linger $USER`) if needed after logout. The service automatically reconnects across proxy/tunnel restarts and stops only on permanent rejection (exit `78`, meaning re-pair). See [Connection lifecycle](../docs/REMOTE_CONTROL.md#connection-lifecycle).

## Updating

- **Gateway:** `docker compose pull builder-gateway && docker compose up -d builder-gateway`
- **Host:** `git pull && ./install.sh` (credentials and sessions are preserved)

## Security summary

- Never expose port `8080` directly to the internet (`compose.yaml` binds `127.0.0.1`).
- On a shared Docker proxy network, set `BUILDER_GATEWAY_PROXY_SECRET` (>= 16 bytes, no edge whitespace; sent in `X-Builder-Proxy-Secret`) and/or `BUILDER_GATEWAY_TRUSTED_PROXIES` so peer containers cannot spoof the identity header.
- The gateway mounts no host filesystem, Docker socket, Builder data, or model credentials.
- Approved shell commands still execute as the OS user running Builder.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| Gateway page does not load | Check DNS/TLS, proxy target, and `docker compose ps builder-gateway`. |
| Host shows offline | Start `builder remote connect` or inspect `journalctl --user -u builder-remote`. |
| Pairing code rejected | Generate a fresh code (10-minute TTL). |
| Connector gets `302`, `401`, or `403` | Exempt only `/api/gateway/connect` from browser SSO. |
| Browser gets `401` | Ensure proxy forwards `BUILDER_GATEWAY_AUTH_HEADER`. |
| Model credentials missing | Add variables to `~/.config/builder/remote.env` and restart the service. |
