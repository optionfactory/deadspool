use crate::config::{SmtpConfig, SmtpTlsConfig};
use crate::messages::{Envelope, MessageStore};
use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use smtp_proto::{AUTH_LOGIN, AUTH_PLAIN, Error as ProtoError, Request};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsStream;

const MAX_COMMAND_LINE_BYTES: usize = 4096;
const MAX_ERRORS_PER_CONNECTION: usize = 5;

enum SmtpStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for SmtpStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for SmtpStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

struct SessionState {
    helo: Option<String>,
    auth_user: Option<String>,
    mail_from: Option<String>,
    rcpt_to: Vec<String>,
    tls: bool,
    errors: usize,
}

impl SessionState {
    fn new() -> Self {
        Self {
            helo: None,
            auth_user: None,
            mail_from: None,
            rcpt_to: Vec::new(),
            tls: false,
            errors: 0,
        }
    }

    fn reset_transaction(&mut self) {
        self.mail_from = None;
        self.rcpt_to.clear();
    }

    fn reset_after_starttls(&mut self) {
        self.helo = None;
        self.auth_user = None;
        self.reset_transaction();
        self.tls = true;
    }
}

pub fn load_tls_acceptor(tls: &SmtpTlsConfig) -> Result<TlsAcceptor> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&tls.certificate)
        .with_context(|| format!("Failed to read TLS certificate '{}'", tls.certificate.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("Failed to parse TLS certificate '{}'", tls.certificate.display()))?;
    if certs.is_empty() {
        anyhow::bail!("No certificates found in '{}'", tls.certificate.display());
    }
    let key = PrivateKeyDer::from_pem_file(&tls.private_key)
        .with_context(|| format!("Failed to parse TLS private key '{}'", tls.private_key.display()))?;
    let server_config =
        ServerConfig::builder_with_provider(Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .context("Failed to configure TLS protocol versions")?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("Invalid SMTP TLS certificate or private key")?;
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

pub async fn serve(
    listener: TcpListener,
    config: Arc<SmtpConfig>,
    store: Arc<MessageStore>,
    tls: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let permits = Arc::new(Semaphore::new(config.max_connections));
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        eprintln!("[SMTP] Accept error: {e}");
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    let mut stream = stream;
                    let _ = stream.write_all(b"421 4.7.0 Too many connections\r\n").await;
                    continue;
                };
                let config = Arc::clone(&config);
                let store = Arc::clone(&store);
                let tls = tls.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_connection(stream, peer, config, store, tls).await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    config: Arc<SmtpConfig>,
    store: Arc<MessageStore>,
    tls: Option<TlsAcceptor>,
) {
    let io_timeout = Duration::from_secs(config.timeout_seconds);
    let mut reader = BufReader::new(SmtpStream::Plain(stream));
    let mut state = SessionState::new();

    if write_line(
        &mut reader,
        io_timeout,
        &format!("220 {} ESMTP Service Ready", config.domain),
    )
    .await
    .is_err()
    {
        return;
    }

    loop {
        let mut line = match read_line_bounded(&mut reader, MAX_COMMAND_LINE_BYTES, io_timeout).await {
            Ok(ReadLine::Line(line)) => line,
            Ok(ReadLine::Eof) => return,
            Ok(ReadLine::TooLong) => {
                let _ = write_line(&mut reader, io_timeout, "500 5.5.2 Command line too long").await;
                if record_error(&mut state, &mut reader, io_timeout).await {
                    return;
                }
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                let _ = write_line(&mut reader, io_timeout, "421 4.4.2 Idle timeout").await;
                return;
            }
            Err(_) => return,
        };

        if line.trim_end_matches(['\r', '\n']).is_empty() {
            continue;
        }
        if !line.ends_with('\n') {
            line.push('\n');
        }

        match Request::parse(&mut line.as_bytes().iter()) {
            Ok(Request::Helo { host }) => {
                state.helo = Some(host.into_owned());
                state.reset_transaction();
                let client = state.helo.as_deref().unwrap_or("");
                if write_line(
                    &mut reader,
                    io_timeout,
                    &format!("250 {} Hello {client}", config.domain),
                )
                .await
                .is_err()
                {
                    return;
                }
            }
            Ok(Request::Ehlo { host }) => {
                state.helo = Some(host.into_owned());
                state.reset_transaction();
                let client = state.helo.as_deref().unwrap_or("");
                let mut caps = vec![
                    format!("{} Hello {client}", config.domain),
                    format!("SIZE {}", config.max_message_bytes),
                    "8BITMIME".to_string(),
                    "SMTPUTF8".to_string(),
                ];
                if tls.is_some() && !state.tls {
                    caps.push("STARTTLS".to_string());
                }
                let auth_needs_tls = tls.is_some() && !state.tls && !config.credentials.is_empty();
                if !auth_needs_tls {
                    caps.push("AUTH PLAIN LOGIN".to_string());
                }
                if write_multiline(&mut reader, io_timeout, 250, &caps).await.is_err() {
                    return;
                }
            }
            Ok(Request::StartTls) => {
                let Some(acceptor) = &tls else {
                    let _ = write_line(&mut reader, io_timeout, "502 5.5.1 STARTTLS not configured").await;
                    continue;
                };
                if state.tls {
                    let _ = write_line(&mut reader, io_timeout, "503 5.5.1 TLS already active").await;
                    continue;
                }
                // Refuse pipelined bytes sent before the TLS handshake (RFC 3207 / CVE-2011-0411).
                if !reader.buffer().is_empty() {
                    let _ = write_line(
                        &mut reader,
                        io_timeout,
                        "501 5.5.4 Unexpected pipelined data after STARTTLS",
                    )
                    .await;
                    return;
                }
                if write_line(&mut reader, io_timeout, "220 2.0.0 Ready to start TLS")
                    .await
                    .is_err()
                {
                    return;
                }
                let SmtpStream::Plain(tcp) = reader.into_inner() else {
                    return;
                };
                let tls_stream = match timeout(io_timeout, acceptor.accept(tcp)).await {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(e)) => {
                        eprintln!("[SMTP] STARTTLS handshake failed from {peer}: {e}");
                        return;
                    }
                    Err(_) => return,
                };
                reader = BufReader::new(SmtpStream::Tls(Box::new(tls_stream)));
                state.reset_after_starttls();
            }
            Ok(Request::Auth {
                mechanism,
                initial_response,
            }) => {
                if tls.is_some() && !state.tls && !config.credentials.is_empty() {
                    let _ = write_line(&mut reader, io_timeout, "530 5.7.0 Must issue a STARTTLS command first").await;
                } else {
                    let initial = (!initial_response.is_empty()).then_some(initial_response.as_ref());
                    if handle_auth(&mut reader, io_timeout, &config, &mut state, mechanism, initial)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                if state.auth_user.is_none() && record_error(&mut state, &mut reader, io_timeout).await {
                    return;
                }
            }
            Ok(Request::Mail { from }) => {
                if state.helo.is_none() {
                    let _ = write_line(&mut reader, io_timeout, "503 5.5.1 Send HELO or EHLO first").await;
                    continue;
                }
                if !config.credentials.is_empty() && state.auth_user.is_none() {
                    let _ = write_line(&mut reader, io_timeout, "530 5.7.0 Authentication required").await;
                    if record_error(&mut state, &mut reader, io_timeout).await {
                        return;
                    }
                    continue;
                }
                if from.size > config.max_message_bytes {
                    let _ = write_line(&mut reader, io_timeout, "552 5.3.4 Message size exceeds fixed limit").await;
                    continue;
                }
                state.mail_from = Some(from.address.into_owned());
                state.rcpt_to.clear();
                if write_line(&mut reader, io_timeout, "250 2.1.0 OK").await.is_err() {
                    return;
                }
            }
            Ok(Request::Rcpt { to }) => {
                if state.mail_from.is_none() {
                    let _ = write_line(&mut reader, io_timeout, "503 5.5.1 Need MAIL FROM first").await;
                    continue;
                }
                if state.rcpt_to.len() >= config.max_recipients {
                    let _ = write_line(&mut reader, io_timeout, "452 4.5.3 Too many recipients").await;
                    continue;
                }
                if to.address.is_empty() {
                    let _ = write_line(&mut reader, io_timeout, "501 5.5.4 Empty recipient address").await;
                    continue;
                }
                state.rcpt_to.push(to.address.into_owned());
                if write_line(&mut reader, io_timeout, "250 2.1.5 OK").await.is_err() {
                    return;
                }
            }
            Ok(Request::Data) => {
                if state.mail_from.is_none() || state.rcpt_to.is_empty() {
                    let _ = write_line(&mut reader, io_timeout, "503 5.5.1 Need MAIL FROM and RCPT TO first").await;
                    continue;
                }
                if write_line(&mut reader, io_timeout, "354 End data with <CR><LF>.<CR><LF>")
                    .await
                    .is_err()
                {
                    return;
                }
                match read_data(&mut reader, config.max_message_bytes, io_timeout).await {
                    Ok(DataOutcome::Message(raw)) => {
                        let envelope = Envelope {
                            mail_from: state.mail_from.take().unwrap_or_default(),
                            rcpt_to: std::mem::take(&mut state.rcpt_to),
                            peer: peer.ip().to_string(),
                            auth_user: state.auth_user.clone(),
                            tls: state.tls,
                        };
                        match store.insert(envelope, raw).await {
                            Ok(summary) => {
                                if write_line(
                                    &mut reader,
                                    io_timeout,
                                    &format!("250 2.0.0 OK: queued as {}", summary.id),
                                )
                                .await
                                .is_err()
                                {
                                    return;
                                }
                            }
                            Err(e) => {
                                eprintln!("[SMTP] Failed to store message: {e:#}");
                                let _ = write_line(&mut reader, io_timeout, "451 4.3.0 Failed to store message").await;
                            }
                        }
                    }
                    Ok(DataOutcome::TooLarge) => {
                        state.reset_transaction();
                        if write_line(&mut reader, io_timeout, "552 5.3.4 Message size exceeds fixed limit")
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
            Ok(Request::Rset) => {
                state.reset_transaction();
                if write_line(&mut reader, io_timeout, "250 2.0.0 OK").await.is_err() {
                    return;
                }
            }
            Ok(Request::Noop { .. }) => {
                if write_line(&mut reader, io_timeout, "250 2.0.0 OK").await.is_err() {
                    return;
                }
            }
            Ok(Request::Vrfy { .. }) => {
                if write_line(
                    &mut reader,
                    io_timeout,
                    "252 2.5.0 Cannot VRFY user, but will accept message",
                )
                .await
                .is_err()
                {
                    return;
                }
            }
            Ok(Request::Quit) => {
                let _ = write_line(&mut reader, io_timeout, "221 2.0.0 Bye").await;
                return;
            }
            Ok(_) => {
                let _ = write_line(&mut reader, io_timeout, "502 5.5.1 Command not implemented").await;
            }
            Err(ProtoError::UnknownCommand) => {
                let _ = write_line(&mut reader, io_timeout, "500 5.5.2 Command not recognized").await;
                if record_error(&mut state, &mut reader, io_timeout).await {
                    return;
                }
            }
            Err(e) => {
                let _ = write_line(&mut reader, io_timeout, &format!("501 5.5.4 {e}")).await;
                if record_error(&mut state, &mut reader, io_timeout).await {
                    return;
                }
            }
        }
    }
}

async fn handle_auth(
    reader: &mut BufReader<SmtpStream>,
    io_timeout: Duration,
    config: &SmtpConfig,
    state: &mut SessionState,
    mechanism: u64,
    initial: Option<&str>,
) -> io::Result<()> {
    if state.helo.is_none() {
        return write_line(reader, io_timeout, "503 5.5.1 Send HELO or EHLO first").await;
    }
    if state.auth_user.is_some() {
        return write_line(reader, io_timeout, "503 5.5.1 Already authenticated").await;
    }

    let (username, password) = match mechanism {
        AUTH_PLAIN => {
            let b64 = match initial {
                Some("=") => String::new(),
                Some(resp) => resp.to_string(),
                None => {
                    write_line(reader, io_timeout, "334 ").await?;
                    match read_line_bounded(reader, MAX_COMMAND_LINE_BYTES, io_timeout).await? {
                        ReadLine::Line(l) => l.trim().to_string(),
                        ReadLine::Eof => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
                        ReadLine::TooLong => {
                            write_line(reader, io_timeout, "501 5.5.4 Auth line too long").await?;
                            return Ok(());
                        }
                    }
                }
            };
            if b64 == "*" {
                return write_line(reader, io_timeout, "501 5.7.0 Authentication cancelled").await;
            }
            let Ok(decoded) = STANDARD.decode(b64.as_bytes()) else {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid base64").await;
            };
            let fields: Vec<&[u8]> = decoded.split(|&b| b == 0).collect();
            if fields.len() != 3 {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid PLAIN credentials").await;
            }
            let (Ok(user), Ok(pass)) = (std::str::from_utf8(fields[1]), std::str::from_utf8(fields[2])) else {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid UTF-8 credentials").await;
            };
            (user.to_string(), pass.to_string())
        }
        AUTH_LOGIN => {
            let user_b64 = match initial {
                Some(resp) => resp.to_string(),
                None => {
                    write_line(reader, io_timeout, "334 VXNlcm5hbWU6").await?;
                    match read_line_bounded(reader, MAX_COMMAND_LINE_BYTES, io_timeout).await? {
                        ReadLine::Line(l) => l.trim().to_string(),
                        ReadLine::Eof => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
                        ReadLine::TooLong => {
                            write_line(reader, io_timeout, "501 5.5.4 Auth line too long").await?;
                            return Ok(());
                        }
                    }
                }
            };
            if user_b64 == "*" {
                return write_line(reader, io_timeout, "501 5.7.0 Authentication cancelled").await;
            }
            let Ok(user_bytes) = STANDARD.decode(user_b64.as_bytes()) else {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid base64").await;
            };
            write_line(reader, io_timeout, "334 UGFzc3dvcmQ6").await?;
            let pass_b64 = match read_line_bounded(reader, MAX_COMMAND_LINE_BYTES, io_timeout).await? {
                ReadLine::Line(l) => l.trim().to_string(),
                ReadLine::Eof => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
                ReadLine::TooLong => {
                    write_line(reader, io_timeout, "501 5.5.4 Auth line too long").await?;
                    return Ok(());
                }
            };
            if pass_b64 == "*" {
                return write_line(reader, io_timeout, "501 5.7.0 Authentication cancelled").await;
            }
            let Ok(pass_bytes) = STANDARD.decode(pass_b64.as_bytes()) else {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid base64").await;
            };
            let (Ok(user), Ok(pass)) = (String::from_utf8(user_bytes), String::from_utf8(pass_bytes)) else {
                return write_line(reader, io_timeout, "501 5.5.4 Invalid UTF-8 credentials").await;
            };
            (user, pass)
        }
        _ => {
            return write_line(reader, io_timeout, "504 5.7.4 Unsupported authentication mechanism").await;
        }
    };

    let valid = if config.credentials.is_empty() {
        true
    } else {
        config.credentials.iter().any(|cred| {
            cred.username == username
                && aws_lc_rs::constant_time::verify_slices_are_equal(cred.password.as_bytes(), password.as_bytes())
                    .is_ok()
        })
    };

    if valid {
        state.auth_user = Some(username);
        write_line(reader, io_timeout, "235 2.7.0 Authentication succeeded").await
    } else {
        write_line(reader, io_timeout, "535 5.7.8 Authentication credentials invalid").await
    }
}

enum ReadLine {
    Line(String),
    TooLong,
    Eof,
}

async fn read_line_bounded(
    reader: &mut BufReader<SmtpStream>,
    max_bytes: usize,
    io_timeout: Duration,
) -> io::Result<ReadLine> {
    let mut buf = Vec::new();
    let mut seen_bytes = 0usize;
    let mut too_long = false;
    loop {
        let available = timeout(io_timeout, reader.fill_buf())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read timeout"))??;
        if available.is_empty() {
            if buf.is_empty() && !too_long {
                return Ok(ReadLine::Eof);
            }
            break;
        }
        if let Some(newline) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..=newline];
            if !too_long && buf.len() + chunk.len() <= max_bytes {
                buf.extend_from_slice(chunk);
            } else {
                too_long = true;
            }
            reader.consume(newline + 1);
            break;
        }
        let len = available.len();
        seen_bytes += len;
        if !too_long && buf.len() + len <= max_bytes {
            buf.extend_from_slice(available);
        } else {
            too_long = true;
        }
        reader.consume(len);
        // Abort if a hostile client sends a huge line with no newline.
        if seen_bytes > max_bytes * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unterminated command line"));
        }
    }
    if too_long {
        return Ok(ReadLine::TooLong);
    }
    Ok(ReadLine::Line(String::from_utf8_lossy(&buf).into_owned()))
}

enum DataOutcome {
    Message(Vec<u8>),
    TooLarge,
}

async fn read_data(
    reader: &mut BufReader<SmtpStream>,
    max_bytes: usize,
    io_timeout: Duration,
) -> io::Result<DataOutcome> {
    let mut message = Vec::new();
    let mut oversized = false;
    let mut drained = 0usize;
    let drain_cap = max_bytes.saturating_mul(2).max(1024 * 1024);

    loop {
        let mut line = Vec::new();
        loop {
            let available = timeout(io_timeout, reader.fill_buf())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "data timeout"))??;
            if available.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF during DATA"));
            }
            if let Some(newline) = available.iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&available[..=newline]);
                reader.consume(newline + 1);
                break;
            }
            let len = available.len();
            line.extend_from_slice(available);
            reader.consume(len);
            if line.len() > max_bytes.saturating_add(1024) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unterminated DATA line"));
            }
        }

        if line == b".\r\n" || line == b".\n" {
            break;
        }
        let content = if line.starts_with(b"..") { &line[1..] } else { &line[..] };

        if !oversized {
            if message.len() + content.len() > max_bytes {
                oversized = true;
                message.clear();
                drained += content.len();
            } else {
                message.extend_from_slice(content);
            }
        } else {
            drained += content.len();
            if drained > drain_cap {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized DATA aborted"));
            }
        }
    }

    if oversized {
        Ok(DataOutcome::TooLarge)
    } else {
        Ok(DataOutcome::Message(message))
    }
}

async fn record_error(state: &mut SessionState, reader: &mut BufReader<SmtpStream>, io_timeout: Duration) -> bool {
    state.errors += 1;
    if state.errors >= MAX_ERRORS_PER_CONNECTION {
        let _ = write_line(reader, io_timeout, "421 4.7.0 Too many errors").await;
        true
    } else {
        false
    }
}

async fn write_line(reader: &mut BufReader<SmtpStream>, io_timeout: Duration, line: &str) -> io::Result<()> {
    let payload = format!("{line}\r\n");
    timeout(io_timeout, async {
        reader.get_mut().write_all(payload.as_bytes()).await?;
        reader.get_mut().flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))?
}

async fn write_multiline(
    reader: &mut BufReader<SmtpStream>,
    io_timeout: Duration,
    code: u16,
    lines: &[String],
) -> io::Result<()> {
    let mut payload = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let sep = if idx + 1 == lines.len() { ' ' } else { '-' };
        payload.push_str(&format!("{code}{sep}{line}\r\n"));
    }
    timeout(io_timeout, async {
        reader.get_mut().write_all(payload.as_bytes()).await?;
        reader.get_mut().flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SmtpCredential;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    async fn read_reply<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> String {
        let mut full = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            full.push_str(&line);
            if line.len() >= 4 && line.as_bytes()[3] == b' ' {
                return full;
            }
        }
    }

    #[tokio::test]
    async fn accepts_authenticated_mail_with_dot_unstuffing_and_enforces_auth() {
        let store = Arc::new(MessageStore::open(None, 10).unwrap());
        let config = Arc::new(SmtpConfig {
            credentials: vec![SmtpCredential {
                username: "sender".into(),
                password: "secret".into(),
            }],
            max_message_bytes: 1024,
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(serve(listener, config, Arc::clone(&store), None, rx));

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        assert!(read_reply(&mut reader).await.starts_with("220 "));

        reader.get_mut().write_all(b"EHLO client.test\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.contains("AUTH PLAIN LOGIN"));

        // MAIL before AUTH is refused when credentials are configured.
        reader
            .get_mut()
            .write_all(b"MAIL FROM:<a@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("530 "));

        // AUTH PLAIN with valid credentials.
        let token = STANDARD.encode(b"\0sender\0secret");
        reader
            .get_mut()
            .write_all(format!("AUTH PLAIN {token}\r\n").as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("235 "));

        // Oversized SIZE parameter is refused up front.
        reader
            .get_mut()
            .write_all(b"MAIL FROM:<a@example.com> SIZE=9999\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("552 "));

        reader
            .get_mut()
            .write_all(b"MAIL FROM:<a@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader
            .get_mut()
            .write_all(b"RCPT TO:<b@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader.get_mut().write_all(b"DATA\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("354 "));
        reader
            .get_mut()
            .write_all(b"Subject: Dot test\r\n\r\n..leading dot\r\n.\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("221 "));

        let page = store.search(None, 0, 10).await;
        assert_eq!(page.total, 1);
        let detail = store.get_detail(&page.messages[0].id).await.unwrap().unwrap();
        assert_eq!(detail.envelope.auth_user.as_deref(), Some("sender"));
        assert_eq!(detail.text.as_deref(), Some(".leading dot\r\n"));

        let _ = tx.send(true);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn closes_the_connection_after_repeated_failed_auth() {
        let store = Arc::new(MessageStore::open(None, 10).unwrap());
        let config = Arc::new(SmtpConfig {
            credentials: vec![SmtpCredential {
                username: "sender".into(),
                password: "secret".into(),
            }],
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(serve(listener, config, store, None, rx));

        let mut reader = BufReader::new(TcpStream::connect(addr).await.unwrap());
        assert!(read_reply(&mut reader).await.starts_with("220 "));
        reader.get_mut().write_all(b"EHLO client.test\r\n").await.unwrap();
        read_reply(&mut reader).await;
        let wrong = format!("AUTH PLAIN {}\r\n", STANDARD.encode(b"\0sender\0guess"));
        for _ in 0..MAX_ERRORS_PER_CONNECTION {
            reader.get_mut().write_all(wrong.as_bytes()).await.unwrap();
            assert!(read_reply(&mut reader).await.starts_with("535 "));
        }
        assert!(read_reply(&mut reader).await.starts_with("421 "));
        let mut rest = String::new();
        assert_eq!(reader.read_line(&mut rest).await.unwrap(), 0);

        let _ = tx.send(true);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn upgrades_connection_with_starttls() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, cert.cert.pem()).unwrap();
        std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();

        let acceptor = load_tls_acceptor(&SmtpTlsConfig {
            certificate: cert_path,
            private_key: key_path,
        })
        .unwrap();

        let store = Arc::new(MessageStore::open(None, 10).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(serve(
            listener,
            Arc::new(SmtpConfig {
                credentials: vec![SmtpCredential {
                    username: "sender".into(),
                    password: "secret".into(),
                }],
                ..Default::default()
            }),
            Arc::clone(&store),
            Some(acceptor),
            rx,
        ));
        let auth_plain = format!("AUTH PLAIN {}\r\n", STANDARD.encode(b"\0sender\0secret"));

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        assert!(read_reply(&mut reader).await.starts_with("220 "));
        reader.get_mut().write_all(b"EHLO client.test\r\n").await.unwrap();
        let ehlo = read_reply(&mut reader).await;
        assert!(ehlo.contains("STARTTLS"));
        assert!(!ehlo.contains("AUTH"));
        // The password must not travel in clear when TLS is on offer.
        reader.get_mut().write_all(auth_plain.as_bytes()).await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("530 "));
        reader.get_mut().write_all(b"STARTTLS\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("220 "));

        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let client_cfg =
            ClientConfig::builder_with_provider(Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));
        let tls_stream = connector
            .connect(
                rustls_pki_types::ServerName::try_from("localhost").unwrap(),
                reader.into_inner(),
            )
            .await
            .unwrap();
        let mut tls_reader = BufReader::new(tls_stream);

        tls_reader.get_mut().write_all(b"EHLO tls.test\r\n").await.unwrap();
        let ehlo = read_reply(&mut tls_reader).await;
        assert!(!ehlo.contains("STARTTLS"));
        assert!(ehlo.contains("AUTH PLAIN LOGIN"));
        tls_reader.get_mut().write_all(auth_plain.as_bytes()).await.unwrap();
        assert!(read_reply(&mut tls_reader).await.starts_with("235 "));
        tls_reader
            .get_mut()
            .write_all(b"MAIL FROM:<tls@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut tls_reader).await.starts_with("250 "));
        tls_reader
            .get_mut()
            .write_all(b"RCPT TO:<inbox@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut tls_reader).await.starts_with("250 "));
        tls_reader.get_mut().write_all(b"DATA\r\n").await.unwrap();
        assert!(read_reply(&mut tls_reader).await.starts_with("354 "));
        tls_reader
            .get_mut()
            .write_all(b"Subject: Encrypted\r\n\r\nhello over tls\r\n.\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut tls_reader).await.starts_with("250 "));
        tls_reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();

        let page = store.search(None, 0, 10).await;
        assert_eq!(page.total, 1);
        let detail = store.get_detail(&page.messages[0].id).await.unwrap().unwrap();
        assert!(detail.envelope.tls);
        assert_eq!(detail.envelope.auth_user.as_deref(), Some("sender"));

        let _ = tx.send(true);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn parses_quoted_local_part_empty_bounce_and_auth_login() {
        let store = Arc::new(MessageStore::open(None, 10).unwrap());
        let config = Arc::new(SmtpConfig {
            credentials: vec![SmtpCredential {
                username: "app".into(),
                password: "pw".into(),
            }],
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(serve(listener, config, Arc::clone(&store), None, rx));

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        assert!(read_reply(&mut reader).await.starts_with("220 "));

        reader.get_mut().write_all(b"ehlo client.test\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250-"));

        reader.get_mut().write_all(b"AUTH LOGIN\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("334 "));
        reader
            .get_mut()
            .write_all(format!("{}\r\n", STANDARD.encode("app")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("334 "));
        reader
            .get_mut()
            .write_all(format!("{}\r\n", STANDARD.encode("pw")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("235 "));

        // Quoted local-part containing '>'.
        reader
            .get_mut()
            .write_all(b"MAIL FROM:<\"odd>name\"@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader
            .get_mut()
            .write_all(b"RCPT TO:<dst@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader.get_mut().write_all(b"DATA\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("354 "));
        reader
            .get_mut()
            .write_all(b"Subject: Quoted\r\n\r\nhi\r\n.\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));

        // Empty reverse-path for bounce messages.
        reader.get_mut().write_all(b"MAIL FROM:<>\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader
            .get_mut()
            .write_all(b"RCPT TO:<dst@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader.get_mut().write_all(b"DATA\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("354 "));
        reader
            .get_mut()
            .write_all(b"Subject: Bounce\r\n\r\nbounce\r\n.\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250 "));
        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();

        let page = store.search(None, 0, 10).await;
        assert_eq!(page.total, 2);
        let bounce = store.get_detail(&page.messages[0].id).await.unwrap().unwrap();
        let quoted = store.get_detail(&page.messages[1].id).await.unwrap().unwrap();
        assert_eq!(bounce.envelope.mail_from, "");
        assert_eq!(quoted.envelope.mail_from, "odd>name@example.com");
        assert_eq!(quoted.envelope.auth_user.as_deref(), Some("app"));

        let _ = tx.send(true);
        server.await.unwrap().unwrap();
    }
}
