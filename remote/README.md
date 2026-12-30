<p align="center"><img src="../docs/assets/builder-mark.svg" width="72" alt="Builder logo"></p>
<h1 align="center">Builder Remote</h1>
<p align="center">Use Builder on your computer from any browser.</p>

![Builder in a browser](../docs/design/screenshots/browser.png)

## On the same computer

```sh
cd /path/to/project
builder remote
```

Open `http://127.0.0.1:7432` and paste the token from the file it names.

## From anywhere

Builder Gateway runs next to your HTTPS proxy or tunnel. Your computer connects out to
it, so your files, model keys and sessions stay where they are.

You need Docker Compose where the gateway runs, and a proxy that signs users in, such as
Caddy, Nginx, Traefik or Pangolin.

### 1. Start the gateway

```sh
cd remote
cp .env.example .env
```

Edit `.env`:

```dotenv
BUILDER_GATEWAY_ORIGIN=https://builder.example.com
BUILDER_GATEWAY_AUTH_HEADER=X-Authenticated-User
COMPOSE_FILE=compose.yaml
```

```sh
docker compose up -d
```

### 2. Set up your proxy

Point it at `http://127.0.0.1:8080`, or join its Docker network with
`proxy-network.yaml` and `BUILDER_PROXY_NETWORK=NAME`. It must:

- forward WebSockets
- set the header above to the signed-in user, replacing any value the client sent
- let `/api/gateway/connect` through without a login

Keep port `8080` private. If other containers share the network, also set
[a proxy secret or trusted proxies](../docs/REMOTE_CONTROL.md#proxy-requirements).

### 3. Connect your computer

Open your gateway's address, sign in and click **Generate connect command**. Run the
command in your project's directory:

```sh
builder remote connect https://builder.example.com --code CODE
```

The code works for 10 minutes. After that, leave out `--code`.

## Pangolin

In your Newt stack's `.env`, set `BUILDER_GATEWAY_ORIGIN=https://builder.example.com` and
`BUILDER_DOMAIN=builder.example.com`. Then run:

```sh
docker compose \
  -f compose.yml \
  -f /path/to/builder/remote/compose.yaml \
  -f /path/to/builder/remote/pangolin-labels.yaml \
  up -d builder-gateway
```

This turns on Pangolin's login and exempts `/api/gateway/connect`. If Newt is on another
network, add `-f /path/to/builder/remote/proxy-network.yaml` and set
`BUILDER_PROXY_NETWORK`.

## Stay connected on Linux

This pairs the computer and installs a systemd user service:

```sh
remote/install-host-service.sh \
  --gateway https://builder.example.com \
  --code CODE \
  --workspace /path/to/project
loginctl enable-linger "$USER"    # stay connected after logout
```

Put model keys in `~/.config/builder/remote.env`. To check on it:

```sh
systemctl --user status builder-remote
journalctl --user -u builder-remote -f
```

To remove it, run `systemctl --user disable --now builder-remote`.

## Update

- Gateway: `docker compose pull builder-gateway && docker compose up -d builder-gateway`
- Computer: `git pull && ./install.sh`

To build the gateway yourself, run
`docker compose -f compose.yaml -f compose.build.yaml build builder-gateway`.

If something doesn't work, see
[Troubleshooting](../docs/REMOTE_CONTROL.md#troubleshooting).
