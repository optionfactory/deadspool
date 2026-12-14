# Security

## Reporting a vulnerability

Report it privately through GitHub: **Security -> Report a vulnerability** on this repository. Do not open a public
issue. Only the latest release is supported; fixes go into a new release.

## What the server is, and what it trusts

`deadspool` is an SMTP sink and web viewer for development and staging environments. It accepts mail over SMTP, stores
it in memory or in a local directory, and shows it in a web interface behind an optional OpenID Connect login. It never
relays or delivers mail outward.

**Mail content is untrusted.** Anyone who can reach the SMTP port (or who holds configured SMTP credentials) can send
arbitrary headers, HTML, CSS, and attachments. The web interface never inserts message headers or plain text as HTML,
and renders HTML email bodies only inside an opaque-origin sandboxed iframe with a restrictive Content-Security-Policy.
Mail senders are still able to fill the sink up to its configured retention limit and push older messages out.

## What the server holds

- **In `storage.data_dir`** (when configured): raw RFC 5322 messages (`<id>.eml`) and metadata sidecars (`<id>.json`,
  holding the SMTP envelope, receive timestamp, and read flag), up to `storage.max_messages`. Files are written
  atomically with mode `0600`. When `storage.data_dir` does not exist yet, it is created with mode `0700`; an existing
  directory is left with the permissions set by the deployment. When `storage.data_dir` is omitted, messages stay in
  memory only and are lost on restart.
- **In the configuration file**: the OIDC `client_secret` (and optional `session_secret`), `api_token`, and SMTP
  `credentials`. When the file holds any of these secrets, the server refuses to start if other users of the machine can
  read it (`mode & 0o007 != 0`; the group may read it). Unknown fields are refused so a misspelled `login` cannot
  silently leave the server open.
- **In `smtp.tls.private_key`** (when SMTP `STARTTLS` is configured): the TLS private key; refused the same way when
  other users can read it.
- **In memory**: the HMAC-SHA256 key that signs session cookies (generated fresh at every start unless
  `login.session_secret` is set), the in-memory search index (up to 64 KiB of text per message), and the raw messages
  when `storage.data_dir` is omitted.
- **Not held**: any list of users or record of which messages a user viewed. A session is only a signed identity and
  expiry in the browser cookie. Sign-ins and refused logins are logged with the user identity; no secret, password, or
  token is ever logged.

## Who can do what

| Who | Can | Cannot, or only within these bounds |
| --- | --- | --- |
| Anyone who reaches the HTTP port | reach `/favicon.svg`, `/favicon-unread.svg` and, with `login`, `/login`, `/oidc/callback`, `/logout` | read any page, asset, message, attachment, or SSE stream without a valid session (or `api_token` on `/api/*`); without `login`, the pages are open and `/api/*` is open only when `api_token` is not set |
| A user signed in and accepted by `login.allow` | list, search, read, download, mark read/unread, delete, and clear all messages: there are no roles | send or relay mail; read files outside `storage.data_dir` (message IDs are checked to `[A-Za-z0-9_-]`) |
| Whoever holds `api_token` (when configured) | call every `/api/*` endpoint via `Authorization: Bearer <token>`, including deletions and SSE, without a cookie session or CSRF headers, whether or not `login` is set | sign in to the UI or reach non-`/api/*` routes |
| Anyone who reaches the SMTP port (or holds `smtp.credentials` when set) | deliver messages into the sink, evicting older messages past `storage.max_messages` | exceed `smtp.max_message_bytes` (default 25 MiB), `smtp.max_recipients` (default 100), `smtp.max_connections` (default 64), or 4 KiB command lines; stay silent longer than `smtp.timeout_seconds` (default 30 s); pipeline commands across `STARTTLS`; try more than 5 passwords on one connection; authenticate before `STARTTLS` when `smtp.tls` and `smtp.credentials` are both set; run script in the viewer or read the viewer's session; relay mail outward |
| The reverse proxy | see in clear what TLS protects: session cookies, `api_token`, and every message; it terminates TLS | (it is trusted: the HTTP server speaks plain HTTP, trusts no forwarded headers, and derives the OIDC redirect URI and CSRF origin from `login.public_url`) |
| The OIDC identity provider | sign in whoever controls an account whose claims satisfy `login.allow` | sign in an account that fails `login.allow` or fails `iss`, `aud`, `azp`, `exp`, `nbf`, `sub`, or `nonce` checks |
| A public certificate authority | issue a certificate accepted by the binary: outbound OIDC requests verify TLS against `webpki-roots` built into the binary, without pinning | with control of the server's outbound network path, a certificate trusted by `webpki-roots` for the provider's token endpoint could forge a login, since the ID token's JWS signature is not checked |
| Other users of the host | reach loopback SMTP and HTTP ports, where the same credentials, login, and token checks apply | read the config file (when it holds secrets), the SMTP TLS private key, or files in `storage.data_dir`, given the modes above |

## Email rendering and browser headers

All frontend assets (HTML, CSS, vanilla ES module JavaScript, SVG favicon, and the three SIL OFL fonts Space Grotesk,
Inter, and JetBrains Mono) are built into the binary. The UI makes no external requests.

- Every HTTP response carries `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`.
- Every `/api/*` response and every OIDC auth route (`/login`, `/oidc/callback`, `/logout`) carries
  `Cache-Control: no-store`.
- The web application page carries:
  `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'`.
  There are no inline scripts and no inline styles on the application page.
- HTML email bodies are served on `/api/messages/{id}/html` and embedded inside
  `<iframe sandbox="allow-popups allow-popups-to-escape-sandbox" referrerpolicy="no-referrer">` (no `allow-scripts`,
  no `allow-same-origin`, no `allow-forms`, no `allow-top-navigation`).
- The `/api/messages/{id}/html` response itself sets:
  `Content-Security-Policy: sandbox allow-popups allow-popups-to-escape-sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; media-src data:; font-src data:; form-action 'none'; base-uri 'none'`.
  Because `sandbox` is enforced in the HTTP header, opening `/api/messages/{id}/html` directly in a tab remains
  sandboxed in an opaque origin.
- Before serving HTML, the server runs an HTML5 pass with `lol_html` that inlines `cid:` (and matching
  `Content-Location`) parts as `data:` URIs, strips `<base>` and `<meta http-equiv="refresh">`, removes `javascript:`,
  `vbscript:`, and `data:` link targets on `<a>`, and adds `target="_blank" rel="noopener noreferrer"` to external
  links.
- When the user clicks "Load remote content" (`?remote=1`), `img-src`, `style-src`, `media-src`, and `font-src` on that
  iframe response are expanded to allow `https: http:`; scripts, forms, and same-origin access stay disabled.
- Attachments are served with `Content-Disposition: attachment` (filename stripped of path separators, quotes,
  semicolons, and control characters) and `X-Content-Type-Options: nosniff`.

## The login and CSRF protection

Authentication is delegated to [`oidc-login`](https://github.com/optionfactory/oidc-login/blob/master/SECURITY.md):

- **Discovery and backchannel HTTP**: fetches `<issuer>/.well-known/openid-configuration` (unless explicit
  `login.endpoints` are set) over HTTPS with `webpki-roots`, no HTTP redirects, HTTP `200` required, and a 256 KiB JSON
  body cap. An `https://` `issuer` refuses `http://` provider endpoints even on loopback.
- **PKCE and signed login cookie**: Authorization Code Flow with PKCE (`S256`), 128-bit `state`, and 128-bit `nonce`,
  sealed with HMAC-SHA256 (domain-separated from session cookies, with `state` authenticated inside the payload) in a
  single `__Host-deadspool_login` cookie holding up to 4 concurrent attempts (`Path=/`, `Max-Age=600`, `HttpOnly`,
  `Secure`, `SameSite=Lax`; without `__Host-` and `Secure` on loopback HTTP).
- **ID token, UserInfo, and CEL**: checks exact 3-part JWT, `iss`, `aud`, `azp`, `exp`, `nbf`, `sub`, and constant-time
  `nonce`; when `fetch_userinfo` is enabled, missing `userinfo_endpoint` or `access_token` fails closed and
  `userinfo.sub` must match `id_token.sub`. `login.allow` is compiled at startup (10,000-iteration budget) and fails
  closed on missing claims, errors, or non-boolean results.
- **Session cookie and CSRF**: `__Host-deadspool_session` (`Path=/`, `HttpOnly`, `Secure`, `SameSite=Lax`, 12 hours by
  default), signed with HMAC-SHA256. Cookie-authenticated `POST`, `PATCH`, `PUT`, and `DELETE` requests require
  `Sec-Fetch-Site: same-origin` and/or a matching normalized `Origin` header (rejecting duplicates, conflicts, or
  missing headers). Requests authenticated via `Authorization: Bearer <api_token>` skip CSRF checks.

## Known limits

- **No roles or per-mailbox isolation**: every signed-in user (and the holder of `api_token`) can read and delete every
  message in the sink.
- **Sessions cannot be revoked individually** before their expiry, except by restarting the server (when using the
  default ephemeral signing key). Signing out clears the cookie in that browser only and does not end the session at
  the identity provider; `/logout` accepts `GET`.
- **Static `api_token`**: when configured, it is a single shared secret without expiry; rotating it requires updating
  the configuration and restarting.
- **No rate limiting or HTTP timeouts**: rate limiting (especially on `/login` and `/oidc/callback`), TLS termination,
  and HSTS belong in the reverse proxy.
- **Remote email content is not proxied**: clicking "Load remote content" makes the viewer's browser fetch external
  images and stylesheets directly (with no referrer, but revealing the viewer's IP address to those hosts).
- **SMTP eviction**: without `smtp.credentials` or network controls on the SMTP port, any client that can connect can
  send enough messages to evict older ones past `storage.max_messages`.
- **SMTP connection slots**: `smtp.timeout_seconds` bounds each read and write, not the session. A client that sends a
  command (such as `NOOP`) within every timeout keeps its connection, and `smtp.max_connections` such clients refuse
  everyone else until they leave.
- **Without `login`**, the UI and API are open to whoever reaches the HTTP port.
- **ID token signature is not checked**: relies on TLS verification of `token_endpoint` using the built-in `webpki-roots`
  (OpenID Connect Core 1.0, 3.1.3.7).
