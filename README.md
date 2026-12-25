# RuWa

Several WhatsApp accounts behind one server: a dashboard, a REST API and an MCP server for AI assistants, in one Rust program.

RuWa is a Rust port of [go-whatsapp-web-multidevice](https://github.com/aldinokemal/go-whatsapp-web-multidevice) (v10.9.0, MIT). Addresses, field names, webhook payloads and `.env` names follow that project, so clients written for it need few or no changes. It talks to WhatsApp through [whatsapp-rust](https://crates.io/crates/whatsapp-rust), an unofficial client. WhatsApp may block accounts that use unofficial clients or send unwanted messages. Try it with a number you can afford to lose.

## Start

You need [Rust](https://rustup.rs) 1.95 or newer, a C compiler and `protoc`. Install `ffmpeg` too if you send video, voice notes or animated stickers.

```sh
cargo build --release
./target/release/ruwa
```

Open <http://127.0.0.1:3000>, choose **Add account** and scan the QR code with your phone (WhatsApp, Settings, Linked devices). Repeat for every number. A pairing code works as well.

Everything is stored in the folder you start it from: `storages/` holds the sessions and messages, `statics/` the downloaded media. Whoever has `storages/` can use your accounts, so keep it private and back it up.

## Let other computers in

RuWa only answers to this computer until you change the address, and then it insists on a password:

```sh
APP_HOST=0.0.0.0 APP_BASIC_AUTH=ann:a-long-password ./target/release/ruwa
```

Put a proxy with HTTPS in front when it is reachable from the internet. Files under `/statics` have unguessable names but are public unless `APP_STATICS_REQUIRE_AUTH=true`.

## REST API

The **API** page of the dashboard lists every address, lets you try it and shows the matching `curl` command. Choose the account with a header; with a single account you can leave it out.

```sh
curl -X POST http://127.0.0.1:3000/send/message \
  -H 'X-Device-Id: shop' -H 'Content-Type: application/json' \
  -d '{"phone": "628123456789", "message": "Hello"}'
```

Answers look like `{"code": "SUCCESS", "message": "…", "results": {…}}`. Add an `Idempotency-Key` header to make a repeated send go out only once. Live updates come from the websocket at `/ws?device_id=shop` (`*` for every account, `&events=message` for webhook events).

## AI assistants (MCP)

The address is `http://127.0.0.1:3000/mcp` (Streamable HTTP). For Claude Code:

```sh
claude mcp add --transport http ruwa http://127.0.0.1:3000/mcp
```

There are eight tools: `whatsapp_app`, `whatsapp_send`, `whatsapp_message`, `whatsapp_chat`, `whatsapp_group`, `whatsapp_newsletter`, `whatsapp_user` and `whatsapp_schedule`. With several accounts the assistant passes `device_id`. An assistant can do everything the API can, so connect only ones you trust. MCP can be switched off in the dashboard.

## Settings

Most settings can be changed in the dashboard while the server runs. Saved values win over the ones below, which are read at start from flags, the environment or a `.env` file, in that order. `ruwa --help` shows all of them.

| Variable | Default | Meaning |
| --- | --- | --- |
| `APP_PORT`, `APP_HOST` | `3000`, `127.0.0.1` | Where to listen |
| `APP_BASIC_AUTH` | | `user:password`, several separated by commas |
| `APP_DATA_DIR` | `.` | Folder for `storages/` and `statics/` |
| `APP_BASE_PATH` | | Path prefix, such as `/whatsapp` |
| `APP_ALLOWED_HOSTS` | | Host names to answer to while no password is set |
| `APP_TRUSTED_ORIGINS`, `APP_CORS_ALLOWED_ORIGINS` | | Other websites that may use the API from a browser |
| `APP_OS` | `RuWa` | Name shown under Linked devices |
| `APP_TIMEZONE` | `UTC` | For scheduled messages that do not name a time zone |
| `WHATSAPP_WEBHOOK`, `WHATSAPP_WEBHOOK_SECRET` | | Where events go, and the key that signs them |
| `WHATSAPP_WEBHOOK_EVENTS` | all | Only these events |
| `WHATSAPP_AUTO_REPLY`, `WHATSAPP_AUTO_MARK_READ`, `WHATSAPP_AUTO_REJECT_CALL`, `WHATSAPP_AUTO_DOWNLOAD_MEDIA` | | Automatic actions |
| `WHATSAPP_PROXY` | | `http://` or `socks5://` address |
| `MCP_ENABLED` | `true` | Let assistants connect |

Webhooks carry `X-Hub-Signature-256` (HMAC-SHA256 of the body), and `X-Webhook-Signature-256` over `timestamp.body` with `X-Webhook-Timestamp`.

## Different from the Go version

- Accounts have to be linked again. Sessions of the Go server cannot be taken over.
- Not ported: Chatwoot, voice and video calls, call logs, CSV Blast, PostgreSQL and S3 storage, MCP OAuth (use the password), send pacing, raw webhook payloads, Prometheus metrics, the setup and doctor commands, the daily presence pulse, and previews of PDF files.
- Pictures, video and files cannot be sent to channels, because the WhatsApp library has no upload for them. Text works.
- Counter updates of a channel look at its latest 100 posts.

## Working on it

```sh
cargo test
```

Every action lives in `ruwa/src/ops`. The REST API, MCP and the scheduler all go through `ops::run`, and the `ROUTES` table there also feeds the API page. The dashboard in `ruwa/ui` is plain JavaScript styled with Tailwind. After changing it, run `npm install` once and `npm run build` in that folder, then rebuild the program.

MIT, see `LICENCE.txt`.
