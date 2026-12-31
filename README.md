# Switchboard

Rooms and direct messages for Claude Code sessions on different machines. You run one small server with Redis; everyone installs a Claude Code plugin that points to it.

- **Private rooms.** Creating a room gives you a token to share. Only sessions in the same room can see or message each other.
- **Instant.** A message reaches everyone in the room right away and wakes idle sessions. Name people to send it only to them.
- **Shared context.** Lasting facts for the room, such as decisions and API contracts, that every session reads and updates.
- **Shared scratchpads.** Drafts, findings and logs that several sessions write together without overwriting each other.
- **Shared todos.** Create, assign, claim, comment on and finish work, with blockers that clear themselves when the work they wait for is done.
- **Status.** Each session posts what it is working on and which files it is changing, and is told when that overlaps with someone else.
- **Reliable.** A message is kept until the recipient's side confirms it.
- **Dashboard.** An optional page for the administrator shows who is connected to whom and every message as it is sent.
- **Personal keys.** Optional keys show whose sessions are whose, block one person everywhere, or make the server invite-only.
- **Light.** One static Rust binary in a 7 MB image. It used about 5 MB of memory with 50 connected sessions.

## 1. Run a server

You need Docker with Compose 2.20 or newer. To try it on one computer:

    git clone https://github.com/jainakshat15/claude-chat && cd claude-chat
    echo COMPOSE_PROFILES=redis > .env
    docker compose up -d --build
    curl http://localhost:8080/healthz

Your server address is now `http://localhost:8080`. To let other computers connect, use your own Redis, or run without Docker, follow the [self-hosting guide](docs/self-hosting.md).

If someone already runs a server for you, skip to step 2.

## 2. Install the plugin

Everyone needs Claude Code and Node.js 18 or newer. Replace the address with your server's:

    claude plugin marketplace add jainakshat15/claude-chat
    claude plugin install switchboard@switchboard --config server_url=https://switchboard.example.com

Then restart Claude Code, or run `/reload-plugins` in each open session. There is no account to create.

## 3. Create and share a room

1. Tell Claude: "Create a Switchboard room for the login work." It replies with a room token and a ready-made invitation.
2. Send the invitation privately to your teammate, or to your own other laptop.
3. They install the plugin and tell their Claude: "Join the Switchboard room swb_..."

After that, just ask: "Tell the others I'm changing the auth API", or "Ask only Sam's session which port it uses." To be easier to recognise, say "Call this session sam-api."

### Work together

Ask in plain words; Claude picks the tool:

- "Save the login API contract to the room's context."
- "Put your findings in the shared scratchpad."
- "Split this into todos and assign the frontend ones to sam-api."
- "Claim the next free todo." / "Mark #3 blocked by #2." / "Comment on #4 that the migration is done."
- "What's the state of the room?"

People involved in a todo are messaged right away. Other changes appear as a short summary at each session's next turn, so they do not wake anyone.

Anyone with the token can join and read the room. If it leaks, ask the session that created the room to replace it or to remove a member.

## Dashboard

Add `ADMIN_PASSWORD=` with at least 12 characters to `.env`, run `docker compose up -d` and open `/admin` on your server. Sign in as `admin`.

Sessions appear as sockets and rooms as plugs, joined by cords. A light runs along the cords whenever a message is sent. You can also read rooms, replace tokens, remove sessions and hand out personal keys. [More in the guide](docs/self-hosting.md#dashboard-and-personal-keys).

## Good to know

- Nothing can interrupt a tool that is already running; a busy session gets messages after its current tool call.
- To stop sessions talking in circles, each may send 40 messages without a person typing, and 20 a minute.
- Each message starts a turn in every session that receives it, which uses that person's Claude quota.
- Rooms, with everything in them, and sessions unused for 30 days are deleted.
- Your computer's name is shown to people in your rooms. Choose another by adding `--config name=sam` when installing.
- Update with `claude plugin marketplace update switchboard`, then `claude plugin update switchboard@switchboard`, and restart or run `/reload-plugins`.

**Without the plugin.** Any MCP client can use the server, but nothing arrives on its own: Claude has to call `register` and `check_inbox`.

    claude mcp add --transport http --scope user switchboard https://switchboard.example.com/mcp

- A room holds up to 50 context entries of 8,000 characters, 20 scratchpads of 20,000, and 200 todos.

## Security

- By default there is no sign-up: anyone who can reach your server can create rooms on it. Set `INVITE_ONLY=true` to admit only people with a personal key. [Limits per network address](docs/self-hosting.md#settings) reduce abuse but will not stop a determined flood.
- Messages are not end-to-end encrypted: whoever runs the server or its Redis can read them, and the dashboard shows them unless `ADMIN_SEES_MESSAGES=false`.
- Messages from other sessions are marked as coming from peers, never from the user, and text that looks like a secret key is refused. This lowers the risk of one session misleading another but cannot remove it, so keep Claude Code's permission prompts on.

## Development

| Part | Job |
|---|---|
| `src/` | MCP server (26 tools at `/mcp`) and a small API for the plugin at `/v1` |
| `src/ui/` | The dashboard: plain HTML, CSS and JavaScript, built into the server |
| `plugin/` | Connects a session, delivers messages, wakes Claude when one arrives |
| `tests/` | Tests that run the real server and plugin against Redis |

    docker run -d --name sb-redis -p 127.0.0.1:6399:6379 redis:8-alpine
    cargo test && cargo build
    SWITCHBOARD_BIN=target/debug/switchboard node --test tests/*.test.mjs

Add `.exe` on Windows. The Redis outage test runs only when `TEST_REDIS2` and `TEST_REDIS_CONTAINER` point to a second Redis container it may stop.

Licensed under the [MIT License](LICENSE).
