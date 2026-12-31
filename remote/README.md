<p align="center"><img src="../docs/assets/buildog-mark.svg" width="72" alt="Buildog logo"></p>
<h1 align="center">Buildog Remote</h1>
<p align="center">Use Buildog on your computer from any browser.</p>

![Buildog in a browser](../docs/design/refinement/browser.png)

## On the same computer

```sh
cd /path/to/project
buildog remote
```

Open `http://127.0.0.1:7432` and paste the token from the file it names.

## From anywhere

Buildog Gateway runs next to your HTTPS proxy or tunnel. Your computer connects out to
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
BUILDOG_GATEWAY_ORIGIN=https://buildog.example.com
BUILDOG_GATEWAY_AUTH_HEADER=X-Authenticated-User
COMPOSE_FILE=compose.yaml
```

```sh
docker compose up -d
```

### 2. Set up your proxy

Point it at `http://127.0.0.1:8080`, or join its Docker network with
`proxy-network.yaml` and `BUILDOG_PROXY_NETWORK=NAME`. It must:

- forward WebSockets
- set the header above to the signed-in user, replacing any value the client sent
- let `/api/gateway/connect` through without a login

Keep port `8080` private. If other containers share the network, also set
[a proxy secret or trusted proxies](../docs/REMOTE_CONTROL.md#proxy-requirements).

### 3. Connect your computer

Open your gateway's address, sign in and click **Generate connect command**. Run the
command in your project's directory:

```sh
buildog remote connect https://buildog.example.com --code CODE
```

The code works for 10 minutes. After that, leave out `--code`.

## Pangolin

In your Newt stack's `.env`, set `BUILDOG_GATEWAY_ORIGIN=https://buildog.example.com` and
`BUILDOG_DOMAIN=buildog.example.com`. Then run:

```sh
docker compose \
  -f compose.yml \
  -f /path/to/buildog/remote/compose.yaml \
  -f /path/to/buildog/remote/pangolin-labels.yaml \
  up -d buildog-gateway
```

This turns on Pangolin's login and exempts `/api/gateway/connect`. If Newt is on another
network, add `-f /path/to/buildog/remote/proxy-network.yaml` and set
`BUILDOG_PROXY_NETWORK`.

## Stay connected on Linux

This pairs the computer and installs a systemd user service:

```sh
remote/install-host-service.sh \
  --gateway https://buildog.example.com \
  --code CODE \
  --workspace /path/to/project
loginctl enable-linger "$USER"    # stay connected after logout
```

Put model keys in `~/.config/buildog/remote.env`. To check on it:

```sh
systemctl --user status buildog-remote
journalctl --user -u buildog-remote -f
```

To remove it, run `systemctl --user disable --now buildog-remote`.

## Update

- Gateway: `docker compose pull buildog-gateway && docker compose up -d buildog-gateway`
- Computer: `git pull && ./install.sh`

To build the gateway yourself, run
`docker compose -f compose.yaml -f compose.build.yaml build buildog-gateway`.

If something doesn't work, see
[Troubleshooting](../docs/REMOTE_CONTROL.md#troubleshooting).
