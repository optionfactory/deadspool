# deadspool

A minimalistic SMTP sink and web viewer in Rust with optional generic OpenID Connect login, CEL claim authorization,
filesystem storage, and optional SMTP `STARTTLS`.

It is one static binary with one optional JSON configuration file and one optional data directory. It accepts mail over
SMTP, never relays or delivers anything outward, speaks plain HTTP, and goes behind a reverse proxy that terminates TLS.
What it holds, who can do what with it, and its limits are in [SECURITY.md](SECURITY.md).

![The inbox and an HTML message](docs/screenshots/message-html.jpg)

<p>
  <img src="docs/screenshots/message-text-attachments.jpg" alt="A plain text message with two attachments" width="49%">
  <img src="docs/screenshots/message-headers.jpg" alt="The SMTP envelope and MIME headers of a message" width="49%">
</p>
<p>
  <img src="docs/screenshots/mobile-inbox.jpg" alt="The inbox on a phone" width="32%">
  <img src="docs/screenshots/mobile-message.jpg" alt="An HTML message on a phone" width="32%">
</p>

## Quick start

Run with no configuration file for local development (SMTP on `127.0.0.1:1025`, HTTP UI on `127.0.0.1:8025`, in-memory
storage retaining up to 500 messages):

```bash
cargo run
```

CLI flags (each also reads an environment variable and overrides the corresponding field in `--config`):

| Flag | Environment variable | Default | Purpose |
| --- | --- | --- | --- |
| `-c, --config <PATH>` | `DEADSPOOL_CONFIG` | none | JSON configuration file |
| `--smtp <ADDR>` | `DEADSPOOL_SMTP` | `127.0.0.1:1025` | SMTP listen address |
| `--http <ADDR>` | `DEADSPOOL_HTTP` | `127.0.0.1:8025` | HTTP listen address |
| `--data-dir <PATH>` | `DEADSPOOL_DATA_DIR` | in-memory | Directory for `<id>.eml` and `<id>.json` files |
| `--max-messages <N>` | `DEADSPOOL_MAX_MESSAGES` | `500` | Maximum retained messages (FIFO eviction) |
| `--dev` | none | off | Serve `src/web/` from disk instead of embedded assets |
| `-V, --version` | none | | Print the version and exit (also shown in the UI when no message is selected) |

## Configuration

Every top-level section is optional. Unknown fields are refused, so a misspelled `login` cannot silently serve the
inbox without authentication. When the configuration file holds secrets (`login`, `api_token`, or `smtp.credentials`),
the server refuses to start if other users on the machine can read it (`chmod o-rwx`). The same check applies to
`smtp.tls.private_key`.

```json
{
  "smtp": {
    "address": "127.0.0.1:1025",
    "domain": "localhost",
    "max_message_bytes": 26214400,
    "max_recipients": 100,
    "max_connections": 64,
    "timeout_seconds": 30,
    "credentials": [
      { "username": "app", "password": "secret" }
    ],
    "tls": {
      "certificate": "/etc/deadspool/cert.pem",
      "private_key": "/etc/deadspool/key.pem"
    }
  },
  "http": {
    "address": "127.0.0.1:8025"
  },
  "storage": {
    "data_dir": "/var/lib/deadspool",
    "max_messages": 500
  },
  "api_token": "optional-bearer-token-for-ci",
  "login": {
    "issuer": "https://accounts.google.com",
    "client_id": "your-client-id",
    "client_secret": "your-client-secret",
    "public_url": "https://mail.example.com",
    "scopes": ["openid", "email"],
    "fetch_userinfo": false,
    "auth_params": {
      "hd": "example.com",
      "prompt": "select_account"
    },
    "allow": "claims.email_verified == true && 'hd' in claims && claims.hd == 'example.com'"
  }
}
```

### Storage

- When `storage.data_dir` is set, each message is stored atomically as `<id>.eml` and `<id>.json` (files `0600`, newly
  created directory `0700`) and reloaded into the in-memory search index at startup.
- When `storage.data_dir` is omitted, messages live in memory only.
- When the message count exceeds `storage.max_messages`, the oldest messages are evicted FIFO.

### SMTP server

- Supports `EHLO`, `HELO`, `MAIL FROM` (including `SIZE`, `BODY=8BITMIME`, `SMTPUTF8`, quoted local-parts, and empty
  `<>` bounces), `RCPT TO`, `DATA` (dot-unstuffing), `RSET`, `NOOP`, `VRFY`, `QUIT`, `AUTH PLAIN`, and `AUTH LOGIN`.
- When `smtp.credentials` is non-empty, `AUTH` is required before `MAIL FROM` and passwords are checked in constant
  time. When `smtp.credentials` is empty, mail is accepted without authentication (and any `AUTH` attempt is accepted
  and recorded in the message envelope). A connection is closed after 5 errors, failed `AUTH` attempts included.
- When `smtp.tls` is configured, `STARTTLS` is advertised and upgrades the connection via `rustls` (`aws-lc-rs`).
  Pipelined bytes sent immediately after `STARTTLS` are refused. With `smtp.credentials` set as well, `AUTH` is
  advertised and accepted only after `STARTTLS`, so passwords never travel in clear.

### OIDC login and CEL `allow` rules

Login is handled by [`oidc-login`](https://github.com/optionfactory/oidc-login). With `login` configured, all pages,
assets, SSE updates, and API calls require a signed session cookie (`__Host-deadspool_session` over HTTPS). Only
`/favicon.svg`, `/favicon-unread.svg`, `/login`, `/oidc/callback`, `/logout`, and `/api/*` requests carrying
`Authorization: Bearer <api_token>` (when `api_token` is set) bypass the browser login.

Configure one redirect URI on your OIDC client: `<public_url>/oidc/callback`. `/login` starts sign-in, `/logout` clears
the session cookie.

- Endpoints are discovered from `<issuer>/.well-known/openid-configuration` (or set explicitly via `login.endpoints`)
  using `aws-lc-rs` and built-in `webpki-roots` (no system CA bundle is required).
- Uses Authorization Code Flow with PKCE (`S256`), `state`, and `nonce`, then issues an HMAC-SHA256 signed session
  cookie valid for 12 hours by default (`login.session_hours`), signed with an ephemeral key generated at every start
  (or `login.session_secret` for multi-instance deployments).
- `allow` is a required [CEL](https://cel.dev/) expression compiled at startup and evaluated against `claims`. Missing
  claims, runtime errors, and non-boolean results all deny access.
- Set `"fetch_userinfo": true` if your provider exposes group or role claims only on `userinfo_endpoint`.

Examples of `allow`:

- Google Workspace domain:
  `claims.email_verified == true && 'hd' in claims && claims.hd == 'optionfactory.net'`
- Keycloak realm role:
  `has(claims.realm_access) && 'roles' in claims.realm_access && 'mail-viewer' in claims.realm_access.roles`
- Group membership (Keycloak, Authentik, Dex, Okta, Entra ID):
  `'groups' in claims && ('devs' in claims.groups || 'qa' in claims.groups)`

## HTTP API

When `api_token` is configured, automated tests can call every `/api/*` endpoint with
`Authorization: Bearer <api_token>`. The token guards `/api/*` with or without `login`: without `login`, every
`/api/*` request needs it, so the browser UI loads but cannot read the inbox.

| Method & Path | Purpose |
| --- | --- |
| `GET /api/config` | Current user, SMTP listen address, retention limit, total and unread counts |
| `GET /api/messages?q=&offset=0&limit=50` | Search and paginate summaries (`x-total-count` header) |
| `GET /api/messages/{id}` | Parsed headers, SMTP envelope, text body, HTML source, attachment list |
| `GET /api/messages/{id}/html` | Prepared HTML body with sandbox CSP (`?remote=1` allows remote images/styles) |
| `GET /api/messages/{id}/raw` | Raw `.eml` (`?download=1` sets `Content-Disposition: attachment`) |
| `GET /api/messages/{id}/attachments/{index}` | Download attachment |
| `PATCH /api/messages/{id}` | Set read state (`{"read": true}` or `{"read": false}`) |
| `POST /api/messages/mark-all-read` | Mark all messages read |
| `DELETE /api/messages/{id}` | Delete one message |
| `DELETE /api/messages` | Clear all messages |
| `GET /api/events` | Server-Sent Events stream (`new`, `updated`, `deleted`, `cleared`, `all_read`, `resync`) |

## Frontend and email rendering

The UI loads nothing from external hosts: HTML, CSS, vanilla ES module JavaScript, the SVG favicons, and the three SIL
Open Font License fonts (Space Grotesk, Inter, JetBrains Mono, `src/web/fonts/OFL.txt`) are embedded in the binary. The
favicon gets an orange dot while there are unread messages, so the browser tab shows when mail arrived. The UI follows
the system light or dark theme (`prefers-color-scheme`).

HTML emails are rendered inside a sandboxed `<iframe sandbox="allow-popups allow-popups-to-escape-sandbox">` with a
strict Content-Security-Policy on `/api/messages/{id}/html`. Inline `cid:` images are rewritten to `data:` URIs on the
server, `<base>` and `<meta http-equiv="refresh">` tags are stripped, external links open in a new tab, and remote
images/stylesheets remain blocked until you click "Load remote content".

The UI uses relative URLs, so a reverse proxy can publish it under a path, such as `https://host/mail/`, when it strips
the prefix before forwarding; `proxy_buffering off` lets the live updates through as they happen:

```nginx
location /mail/ {
    proxy_pass http://127.0.0.1:8025/;
    proxy_buffering off;
}
```

With `login`, set `login.public_url` to `https://host/mail` and register `https://host/mail/oidc/callback` on the OIDC
client: the return after sign-in and the links of the sign-in pages then carry the prefix.

## Building

```bash
make test
make build-release
```

`make build-release` writes a static binary to `target/x86_64-unknown-linux-musl/release/deadspool` (requires
`rustup target add x86_64-unknown-linux-musl`). `make run` runs in `--dev` mode serving `src/web/` directly from disk.
`make check-updates` checks for newer crate versions (`cargo-edit`), and `make publish-github` builds and uploads a
tagged GitHub release with `SHA256SUMS`.
