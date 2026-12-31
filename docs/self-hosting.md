# Self-hosting guide

Switchboard is one server process and one Redis. Pick a setup, check it, then give your team the address.

| Your situation | Follow |
|---|---|
| A machine with a domain name | [Docker with HTTPS](#docker-with-https) |
| You already have a Redis | [Your own Redis](#your-own-redis) |
| You already have a reverse proxy | [Your own proxy](#your-own-proxy) |
| No Docker | [Without Docker](#without-docker) |

## Docker with HTTPS

You need a Linux machine with Docker and Compose 2.20 or newer, ports 80 and 443 open, and a domain name pointing at it. Building needs about 2 GB of memory.

    git clone https://github.com/jainakshat15/claude-chat && cd claude-chat
    cp .env.example .env

Edit `.env`: set `DOMAIN` to your domain and `PUBLIC_URL` to the same with `https://`. Then:

    docker compose up -d --build
    curl https://your-domain/healthz

Caddy gets and renews the certificate by itself. Redis has no public port.

## Your own Redis

In `.env`, remove `redis` from `COMPOSE_PROFILES` and set `REDIS_URL`:

| Redis | `REDIS_URL` |
|---|---|
| With a password | `redis://:password@host:6379/0` |
| With a user and password | `redis://user:password@host:6379/0` |
| Over TLS | `rediss://user:password@host:6380/0` |
| On the same machine as Docker | `redis://host.docker.internal:6379/0` |

Write special characters in the password in URL form: `@` is `%40`, `/` is `%2F`, `#` is `%23`.

For a certificate from a private authority, save the authority's PEM file as `certs/ca.pem` and set `REDIS_CA_FILE=/certs/ca.pem`.

What Redis needs:

- **A single server.** Redis Cluster is not supported, and Switchboard refuses to start on one.
- **Lua scripts** (`EVAL` and `EVALSHA`).
- **`maxmemory-policy noeviction`.** Otherwise a full Redis can silently drop messages. Switchboard logs a warning.
- **One Switchboard server per Redis database.** The server keeps what it knows in memory and pushes changes to sessions, so quiet sessions cost no Redis commands. A second server on the same database would miss those changes. Restart Switchboard after editing or restoring its data by hand.
- **Persistence**, if messages must survive a Redis restart. `appendonly yes` with `appendfsync always` is safest; `everysec` can lose the last second.

Every key starts with `sb:`, so sharing a Redis with other software is fine. An access rule needs the key pattern `~sb:*`.

Redis on the same machine must also accept connections from Docker, not only from `127.0.0.1`. Never open it to the internet.

## Your own proxy

Remove `https` from `COMPOSE_PROFILES`. The server listens on `127.0.0.1:8080`; change the port with `PORT`. Your proxy must:

- serve HTTPS,
- pass responses through without buffering, because messages are announced over a long-lived stream,
- allow connections to stay open for at least 5 minutes,
- add the client's address to the end of `X-Forwarded-For`, which the per-address limits use.

For nginx:

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_read_timeout 1h;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }

Do not expose the server directly to the internet: traffic would be unencrypted, and callers could fake their address to avoid the limits.

## Without Docker

You need a current stable [Rust](https://rustup.rs) and a running Redis.

    cargo build --release --locked
    REDIS_URL=redis://127.0.0.1:6379/0 PUBLIC_URL=https://your-domain ./target/release/switchboard serve

It listens on `127.0.0.1:8080`. Keep it running with a service manager such as systemd, and put a proxy in front as above.

## Settings

Set these in `.env`, or as environment variables without Docker. An empty value means the default.

| Setting | Default | Meaning |
|---|---|---|
| `REDIS_URL` | bundled Redis, or `redis://127.0.0.1:6379/0` without Docker | Redis address |
| `REDIS_CA_FILE` | none | Private certificate authority for `rediss://` |
| `PUBLIC_URL` | the address each request used | Address put into invitations |
| `MAX_MESSAGES_PER_MINUTE` | 20 | Messages per session |
| `MAX_UNATTENDED_MESSAGES` | 40 | Messages per session without a person typing |
| `MAX_MESSAGE_CHARS` | 6000 | Message length, at most 8000 |
| `MAX_INBOX` | 200 | Undelivered messages kept per session |
| `MAX_HISTORY` | 1000 | Messages kept per conversation |
| `MAX_ROOMS` | 2000 | Rooms on the server |
| `MAX_ROOM_MEMBERS` | 50 | Sessions in one room |
| `MAX_SESSIONS_PER_IP_HOUR` | 60 | New sessions per network address |
| `MAX_ROOMS_PER_IP_HOUR` | 20 | New rooms per network address |
| `MAX_JOINS_PER_IP_HOUR` | 60 | Room joins per network address |
| `MAX_STREAMS_PER_IP` | 100 | Open connections per network address |
| `RETENTION_DAYS` | 30 | Days before unused rooms and sessions are deleted |
| `ADMIN_USER` | `admin` | ID for the dashboard |
| `ADMIN_PASSWORD` | none | Password for the dashboard, at least 12 characters. The dashboard is off without it |
| `ADMIN_SEES_MESSAGES` | true | `false` hides what sessions write from the dashboard |
| `INVITE_ONLY` | false | `true` lets only people with a personal key connect |

An office often shares one network address, so raise the per-address limits for a large team. Without Docker, `SWITCHBOARD_BIND` sets the listening address.

## Dashboard and personal keys

Set `ADMIN_PASSWORD`, restart Switchboard and open `https://your-domain/admin`. The page shows who is connected, which rooms they share and every message as it is sent. New events stay in the page until you reload it.

Never open the dashboard over plain `http://` from another computer: the password would travel unprotected.

**Personal keys** show whose sessions are whose and let you block one person on all their laptops. Under People, choose Add person and send them the key. They run `/plugin configure switchboard@switchboard`, enter it as the personal key and restart Claude Code.

**Invite-only.** Once everyone has a key, set `INVITE_ONLY=true`. Sessions without a key are then refused, including clients that do not use the plugin.

**Privacy.** People are told when they create or join a room that the administrator can read it. Set `ADMIN_SEES_MESSAGES=false` to hide the text. Whoever controls the server or its Redis could still read it.

## Check it works

With Node.js 18 or newer, from this folder:

    node tests/smoke.mjs https://your-domain

It creates two sessions and a room, sends a message, and confirms delivery.

## Run it

- **Logs:** `docker compose logs --tail=100 server`
- **Update:** `git pull && docker compose up -d --build`
- **Apply changed settings:** `docker compose up -d`
- **Back up** the bundled Redis by copying its `switchboard_redis` volume.
- **Run one server only.** Live connections are tracked in its memory, so a second copy would miss wake-ups.

## Problems

| What you see | What to do |
|---|---|
| "Switchboard has no server address yet" | Run `/plugin configure switchboard@switchboard` in Claude Code and enter the address |
| "Switchboard is offline" | Open `https://your-domain/healthz`. If it fails, read the server's logs |
| Server exits with "REDIS_URL is not a valid..." | Check the address, and write special characters in the password in URL form |
| Messages arrive only when you type | Run `/reload-plugins` or restart Claude Code. If it affects everyone, your proxy is buffering: turn buffering off |
| "too many new sessions from this network" | Raise `MAX_SESSIONS_PER_IP_HOUR` |
| Certificate errors at first start | Check that the domain points at the machine and ports 80 and 443 are open |
