use crate::render::{InlinePart, PreparedHtml, prepare_html};
use anyhow::{Context, Result};
use jiff::Timestamp;
use mail_parser::{AddressList, HeaderValue, Message, MessageParser, MessagePart, PartKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{RwLock, broadcast};

const MAX_SEARCH_TEXT_BYTES: usize = 64 * 1024;
const EVENT_CHANNEL_CAPACITY: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Envelope {
    pub mail_from: String,
    pub rcpt_to: Vec<String>,
    pub peer: String,
    pub auth_user: Option<String>,
    pub tls: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MailboxAddress {
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageSummary {
    pub id: String,
    pub received_at: Timestamp,
    pub from: Vec<MailboxAddress>,
    pub to: Vec<MailboxAddress>,
    pub cc: Vec<MailboxAddress>,
    pub subject: String,
    pub snippet: String,
    pub size: usize,
    pub attachments: usize,
    pub has_html: bool,
    pub has_text: bool,
    pub read: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentInfo {
    pub index: usize,
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    pub inline: bool,
    pub content_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HeaderEntry {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageDetail {
    #[serde(flatten)]
    pub summary: MessageSummary,
    pub reply_to: Vec<MailboxAddress>,
    pub bcc: Vec<MailboxAddress>,
    pub date: Option<String>,
    pub message_id: Option<String>,
    pub envelope: Envelope,
    pub headers: Vec<HeaderEntry>,
    pub text: Option<String>,
    pub html_source: Option<String>,
    pub has_remote_resources: bool,
    pub attachment_list: Vec<AttachmentInfo>,
}

pub struct AttachmentData {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoreEvent {
    New {
        message: MessageSummary,
        total: usize,
        unread: usize,
    },
    Updated {
        id: String,
        read: bool,
        total: usize,
        unread: usize,
    },
    Deleted {
        id: String,
        total: usize,
        unread: usize,
    },
    Cleared,
    AllRead {
        total: usize,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchPage {
    pub total: usize,
    pub unread: usize,
    pub messages: Vec<MessageSummary>,
}

/// On-disk sidecar stored next to `<id>.eml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMetadata {
    id: String,
    received_at: Timestamp,
    envelope: Envelope,
    read: bool,
}

struct IndexedMessage {
    summary: MessageSummary,
    envelope: Envelope,
    search_text: String,
    /// Only populated in pure in-memory mode (`data_dir == None`).
    raw: Option<Vec<u8>>,
}

pub struct MessageStore {
    data_dir: Option<PathBuf>,
    max_messages: usize,
    sequence: AtomicU64,
    entries: RwLock<BTreeMap<String, IndexedMessage>>,
    events: broadcast::Sender<StoreEvent>,
}

impl MessageStore {
    pub fn open(data_dir: Option<PathBuf>, max_messages: usize) -> Result<Self> {
        let mut entries = BTreeMap::new();
        if let Some(dir) = &data_dir {
            if !dir.exists() {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .with_context(|| format!("Failed to create data directory '{}'", dir.display()))?;
            }
            entries = load_from_disk(dir)?;
            while entries.len() > max_messages {
                if let Some((oldest_id, _)) = entries.pop_first() {
                    remove_files(dir, &oldest_id);
                }
            }
        }
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Ok(Self {
            data_dir,
            max_messages,
            sequence: AtomicU64::new(0),
            entries: RwLock::new(entries),
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StoreEvent> {
        self.events.subscribe()
    }

    pub async fn insert(&self, envelope: Envelope, raw: Vec<u8>) -> Result<MessageSummary> {
        let received_at = Timestamp::now();
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed);
        let id = generate_id(received_at, seq)?;
        let indexed = index_message(
            id.clone(),
            received_at,
            envelope.clone(),
            false,
            &raw,
            self.data_dir.is_none(),
        );
        let summary = indexed.summary.clone();

        if let Some(dir) = &self.data_dir {
            let dir = dir.clone();
            let id_disk = id.clone();
            let meta = StoredMetadata {
                id: id.clone(),
                received_at,
                envelope,
                read: false,
            };
            tokio::task::spawn_blocking(move || write_message_files(&dir, &id_disk, &raw, &meta))
                .await
                .context("Storage task panicked")??;
        }

        let mut evicted = Vec::new();
        let (total, unread) = {
            let mut guard = self.entries.write().await;
            guard.insert(id, indexed);
            while guard.len() > self.max_messages {
                if let Some((oldest_id, _)) = guard.pop_first() {
                    evicted.push(oldest_id);
                }
            }
            let total = guard.len();
            let unread = guard.values().filter(|entry| !entry.summary.read).count();
            (total, unread)
        };

        if let Some(dir) = &self.data_dir
            && !evicted.is_empty()
        {
            let dir = dir.clone();
            let to_delete = evicted.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for old_id in to_delete {
                    remove_files(&dir, &old_id);
                }
            })
            .await;
        }

        for old_id in evicted {
            let _ = self.events.send(StoreEvent::Deleted {
                id: old_id,
                total,
                unread,
            });
        }
        let _ = self.events.send(StoreEvent::New {
            message: summary.clone(),
            total,
            unread,
        });
        Ok(summary)
    }

    pub async fn search(&self, query: Option<&str>, offset: usize, limit: usize) -> SearchPage {
        let terms: Vec<String> = query.unwrap_or("").split_whitespace().map(str::to_lowercase).collect();
        let guard = self.entries.read().await;
        let unread = guard.values().filter(|entry| !entry.summary.read).count();
        let mut matched = Vec::new();
        let mut total = 0;

        for entry in guard.values().rev() {
            if !terms.iter().all(|term| entry.search_text.contains(term)) {
                continue;
            }
            if total >= offset && matched.len() < limit {
                matched.push(entry.summary.clone());
            }
            total += 1;
        }

        SearchPage {
            total,
            unread,
            messages: matched,
        }
    }

    pub async fn counts(&self) -> (usize, usize) {
        let guard = self.entries.read().await;
        let total = guard.len();
        let unread = guard.values().filter(|entry| !entry.summary.read).count();
        (total, unread)
    }

    pub async fn get_detail(&self, id: &str) -> Result<Option<MessageDetail>> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        let Some((summary, envelope, raw)) = self.load_entry_raw(id).await? else {
            return Ok(None);
        };
        Ok(Some(parse_detail(summary, envelope, &raw)))
    }

    pub async fn get_prepared_html(&self, id: &str) -> Result<Option<PreparedHtml>> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        let Some((_, _, raw)) = self.load_entry_raw(id).await? else {
            return Ok(None);
        };
        let Some(parsed) = MessageParser::new().parse(&raw) else {
            return Ok(None);
        };
        let Some(html) = join_html_bodies(&parsed) else {
            return Ok(None);
        };
        let inline_parts = collect_inline_parts(&parsed);
        let prepared = prepare_html(&html, &inline_parts).context("Failed to rewrite the HTML body")?;
        Ok(Some(prepared))
    }

    pub async fn get_raw(&self, id: &str) -> Result<Option<Vec<u8>>> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        Ok(self.load_entry_raw(id).await?.map(|(_, _, raw)| raw))
    }

    pub async fn get_attachment(&self, id: &str, index: usize) -> Result<Option<AttachmentData>> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        let Some((_, _, raw)) = self.load_entry_raw(id).await? else {
            return Ok(None);
        };
        let Some(parsed) = MessageParser::new().parse(&raw) else {
            return Ok(None);
        };
        let parts = collect_attachment_parts(&parsed);
        let Some(part) = parts.get(index) else {
            return Ok(None);
        };
        Ok(Some(AttachmentData {
            filename: attachment_filename(part, index),
            content_type: format_content_type(part),
            data: part.decoded().into_owned(),
        }))
    }

    pub async fn set_read(&self, id: &str, read: bool) -> Result<bool> {
        if !is_safe_id(id) {
            return Ok(false);
        }
        // The sidecar is written under the lock: a delete running meanwhile would otherwise find it gone and leave the
        // rewritten one behind without its message.
        let mut guard = self.entries.write().await;
        let Some(entry) = guard.get(id) else {
            return Ok(false);
        };
        if entry.summary.read == read {
            return Ok(true);
        }
        let meta = StoredMetadata {
            id: entry.summary.id.clone(),
            received_at: entry.summary.received_at,
            envelope: entry.envelope.clone(),
            read,
        };
        if let Some(dir) = &self.data_dir {
            let dir = dir.clone();
            let id_disk = id.to_string();
            tokio::task::spawn_blocking(move || write_metadata_file(&dir, &id_disk, &meta))
                .await
                .context("Storage task panicked")??;
        }
        if let Some(entry) = guard.get_mut(id) {
            entry.summary.read = read;
        }
        let total = guard.len();
        let unread = guard.values().filter(|entry| !entry.summary.read).count();
        drop(guard);

        let _ = self.events.send(StoreEvent::Updated {
            id: id.to_string(),
            read,
            total,
            unread,
        });
        Ok(true)
    }

    pub async fn mark_all_read(&self) -> Result<()> {
        // Written under the lock for the same reason as in `set_read`.
        let mut guard = self.entries.write().await;
        let updates: Vec<StoredMetadata> = guard
            .values()
            .filter(|entry| !entry.summary.read)
            .map(|entry| StoredMetadata {
                id: entry.summary.id.clone(),
                received_at: entry.summary.received_at,
                envelope: entry.envelope.clone(),
                read: true,
            })
            .collect();
        if let Some(dir) = &self.data_dir
            && !updates.is_empty()
        {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                for meta in updates {
                    write_metadata_file(&dir, &meta.id, &meta)?;
                }
                Ok(())
            })
            .await
            .context("Storage task panicked")??;
        }
        for entry in guard.values_mut() {
            entry.summary.read = true;
        }
        let total = guard.len();
        drop(guard);

        let _ = self.events.send(StoreEvent::AllRead { total });
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> Result<bool> {
        if !is_safe_id(id) {
            return Ok(false);
        }
        let Some((total, unread)) = ({
            let mut guard = self.entries.write().await;
            if guard.remove(id).is_none() {
                None
            } else {
                let total = guard.len();
                let unread = guard.values().filter(|entry| !entry.summary.read).count();
                Some((total, unread))
            }
        }) else {
            return Ok(false);
        };
        if let Some(dir) = &self.data_dir {
            let dir = dir.clone();
            let id_disk = id.to_string();
            let _ = tokio::task::spawn_blocking(move || remove_files(&dir, &id_disk)).await;
        }
        let _ = self.events.send(StoreEvent::Deleted {
            id: id.to_string(),
            total,
            unread,
        });
        Ok(true)
    }

    pub async fn clear(&self) -> Result<()> {
        let ids: Vec<String> = {
            let mut guard = self.entries.write().await;
            let ids = guard.keys().cloned().collect();
            guard.clear();
            ids
        };
        if let Some(dir) = &self.data_dir {
            let dir = dir.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for id in ids {
                    remove_files(&dir, &id);
                }
            })
            .await;
        }
        let _ = self.events.send(StoreEvent::Cleared);
        Ok(())
    }

    async fn load_entry_raw(&self, id: &str) -> Result<Option<(MessageSummary, Envelope, Vec<u8>)>> {
        let (summary, envelope, mem_raw) = {
            let guard = self.entries.read().await;
            let Some(entry) = guard.get(id) else {
                return Ok(None);
            };
            (entry.summary.clone(), entry.envelope.clone(), entry.raw.clone())
        };
        if let Some(raw) = mem_raw {
            return Ok(Some((summary, envelope, raw)));
        }
        let Some(dir) = &self.data_dir else {
            return Ok(None);
        };
        let path = eml_path(dir, id);
        match tokio::fs::read(&path).await {
            Ok(raw) => Ok(Some((summary, envelope, raw))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("Failed to read '{}'", path.display())),
        }
    }
}

pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn generate_id(now: Timestamp, seq: u64) -> Result<String> {
    let millis = now.as_millisecond().max(0) as u64;
    let mut rand_bytes = [0u8; 4];
    aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut rand_bytes)
        .map_err(|_| anyhow::anyhow!("No randomness available for message ID"))?;
    let suffix = u32::from_be_bytes(rand_bytes);
    let seq_low = (seq & 0xffff) as u16;
    Ok(format!("{millis:013}-{seq_low:04x}-{suffix:08x}"))
}

fn eml_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.eml"))
}

fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut rand_bytes = [0u8; 4];
    let _ = aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut rand_bytes);
    let nonce = u32::from_be_bytes(rand_bytes);
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".{nonce:08x}.tmp"));
    let tmp = PathBuf::from(tmp);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("Failed to create '{}'", tmp.display()))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_data()) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("Failed to rename '{}' to '{}'", tmp.display(), path.display()));
    }
    Ok(())
}

fn write_message_files(dir: &Path, id: &str, raw: &[u8], meta: &StoredMetadata) -> Result<()> {
    write_private_atomic(&eml_path(dir, id), raw)?;
    write_metadata_file(dir, id, meta)?;
    Ok(())
}

fn write_metadata_file(dir: &Path, id: &str, meta: &StoredMetadata) -> Result<()> {
    let bytes = serde_json::to_vec(meta)?;
    write_private_atomic(&meta_path(dir, id), &bytes)
}

fn remove_files(dir: &Path, id: &str) {
    let _ = fs::remove_file(eml_path(dir, id));
    let _ = fs::remove_file(meta_path(dir, id));
}

fn load_from_disk(dir: &Path) -> Result<BTreeMap<String, IndexedMessage>> {
    let mut entries = BTreeMap::new();
    for item in fs::read_dir(dir).with_context(|| format!("Failed to read '{}'", dir.display()))? {
        let item = item?;
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let Some((stem, extension)) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.split_once('.'))
        else {
            continue;
        };
        if !is_safe_id(stem) {
            continue;
        }
        let interrupted_write =
            (extension.starts_with("eml.") || extension.starts_with("json.")) && extension.ends_with(".tmp");
        let orphan_sidecar = extension == "json" && !eml_path(dir, stem).exists();
        if interrupted_write || orphan_sidecar {
            let _ = fs::remove_file(&path);
            continue;
        }
        if extension != "eml" {
            continue;
        }
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let meta = fs::read(meta_path(dir, stem))
            .ok()
            .and_then(|b| serde_json::from_slice::<StoredMetadata>(&b).ok());
        let (received_at, envelope, read) = match meta {
            Some(m) => (m.received_at, m.envelope, m.read),
            None => {
                let ts = item
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| Timestamp::try_from(t).ok())
                    .unwrap_or_else(Timestamp::now);
                (ts, Envelope::default(), false)
            }
        };
        let indexed = index_message(stem.to_string(), received_at, envelope, read, &raw, false);
        entries.insert(stem.to_string(), indexed);
    }
    Ok(entries)
}

fn index_message(
    id: String,
    received_at: Timestamp,
    envelope: Envelope,
    read: bool,
    raw: &[u8],
    keep_raw: bool,
) -> IndexedMessage {
    let parsed = MessageParser::new().parse(raw);
    let mut from = parsed
        .as_ref()
        .and_then(|m| m.from())
        .map(extract_addresses)
        .unwrap_or_default();
    if from.is_empty() && !envelope.mail_from.is_empty() {
        from.push(MailboxAddress {
            name: None,
            address: envelope.mail_from.clone(),
        });
    }
    let mut to = parsed
        .as_ref()
        .and_then(|m| m.to())
        .map(extract_addresses)
        .unwrap_or_default();
    if to.is_empty() {
        for rcpt in &envelope.rcpt_to {
            to.push(MailboxAddress {
                name: None,
                address: rcpt.clone(),
            });
        }
    }
    let cc = parsed
        .as_ref()
        .and_then(|m| m.cc())
        .map(extract_addresses)
        .unwrap_or_default();
    let subject = parsed.as_ref().and_then(|m| m.subject()).unwrap_or("").to_string();
    let snippet = parsed
        .as_ref()
        .and_then(|m| m.body_preview(180))
        .map(|s| collapse_whitespace(&s))
        .unwrap_or_default();
    // html_body() and text_body() also list the other kind standing in for a missing one (RFC 8621).
    let has_html = parsed
        .as_ref()
        .is_some_and(|m| m.html_body().any(|part| matches!(part.kind(), PartKind::Html)));
    let has_text = parsed
        .as_ref()
        .is_some_and(|m| m.text_body().any(|part| matches!(part.kind(), PartKind::Text)));
    let attachments = parsed
        .as_ref()
        .map(|m| collect_attachment_parts(m).iter().filter(|p| !p.is_inline()).count())
        .unwrap_or(0);

    let mut search = String::new();
    push_search(&mut search, &subject);
    push_search(&mut search, &envelope.mail_from);
    for rcpt in &envelope.rcpt_to {
        push_search(&mut search, rcpt);
    }
    for addr in from.iter().chain(to.iter()).chain(cc.iter()) {
        if let Some(name) = &addr.name {
            push_search(&mut search, name);
        }
        push_search(&mut search, &addr.address);
    }
    if let Some(m) = &parsed {
        if let Some(text) = join_text_bodies(m) {
            push_search_capped(&mut search, &text, MAX_SEARCH_TEXT_BYTES);
        } else if let Some(html) = join_html_bodies(m) {
            let plain = mail_parser::html_to_text(&html);
            push_search_capped(&mut search, &plain, MAX_SEARCH_TEXT_BYTES);
        }
    }

    let summary = MessageSummary {
        id,
        received_at,
        from,
        to,
        cc,
        subject,
        snippet,
        size: raw.len(),
        attachments,
        has_html,
        has_text,
        read,
    };

    IndexedMessage {
        summary,
        envelope,
        search_text: search.to_lowercase(),
        raw: keep_raw.then(|| raw.to_vec()),
    }
}

fn parse_detail(summary: MessageSummary, envelope: Envelope, raw: &[u8]) -> MessageDetail {
    let parsed = MessageParser::new().parse(raw);
    let Some(parsed) = parsed else {
        return MessageDetail {
            summary,
            reply_to: Vec::new(),
            bcc: Vec::new(),
            date: None,
            message_id: None,
            envelope,
            headers: Vec::new(),
            text: Some(String::from_utf8_lossy(raw).into_owned()),
            html_source: None,
            has_remote_resources: false,
            attachment_list: Vec::new(),
        };
    };

    let reply_to = parsed.reply_to().map(extract_addresses).unwrap_or_default();
    let bcc = parsed.bcc().map(extract_addresses).unwrap_or_default();
    let date = parsed.date().map(|d| d.to_rfc3339());
    let message_id = parsed.message_id().map(str::to_string);
    let headers = parsed
        .headers()
        .iter()
        .map(|h| HeaderEntry {
            name: h.raw_name().to_string(),
            value: format_header_value(h.value(), h.raw_value()),
        })
        .collect();
    let text = join_text_bodies(&parsed);
    let html_source = join_html_bodies(&parsed);
    let has_remote_resources = html_source.as_deref().is_some_and(|html| {
        let inline_parts = collect_inline_parts(&parsed);
        prepare_html(html, &inline_parts).is_ok_and(|prepared| prepared.has_remote_resources)
    });
    let attachment_list = collect_attachment_parts(&parsed)
        .iter()
        .enumerate()
        .map(|(index, part)| AttachmentInfo {
            index,
            filename: attachment_filename(part, index),
            content_type: format_content_type(part),
            size: part.decoded_len(),
            inline: part.is_inline(),
            content_id: part.content_id().map(str::to_string),
        })
        .collect();

    MessageDetail {
        summary,
        reply_to,
        bcc,
        date,
        message_id,
        envelope,
        headers,
        text,
        html_source,
        has_remote_resources,
        attachment_list,
    }
}

fn extract_addresses(list: AddressList<'_>) -> Vec<MailboxAddress> {
    list.mailboxes()
        .filter_map(|m| {
            let address = m.address()?.to_string();
            Some(MailboxAddress {
                name: m.name().map(str::to_string),
                address,
            })
        })
        .collect()
}

fn join_text_bodies(parsed: &Message<'_>) -> Option<String> {
    let parts: Vec<String> = parsed.text_bodies().map(|cow| cow.into_owned()).collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn join_html_bodies(parsed: &Message<'_>) -> Option<String> {
    let parts: Vec<String> = parsed
        .html_body()
        .filter_map(|part| part.html_utf8().or_else(|| part.text()))
        .map(|cow| cow.into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn collect_inline_parts(parsed: &Message<'_>) -> HashMap<String, InlinePart> {
    let mut map = HashMap::new();
    for part in parsed.parts() {
        if part.is_multipart() || part.is_message() {
            continue;
        }
        let cid = part
            .content_id()
            .map(|s| s.trim_matches(|c| c == '<' || c == '>').to_ascii_lowercase());
        let loc = part.content_location().map(|s| s.trim().to_ascii_lowercase());
        if cid.is_none() && loc.is_none() {
            continue;
        }
        let inline = InlinePart {
            content_type: format_content_type(&part),
            data: part.decoded().into_owned(),
        };
        if let Some(cid) = cid {
            map.insert(cid, inline.clone());
        }
        if let Some(loc) = loc {
            map.insert(loc, inline);
        }
    }
    map
}

fn collect_attachment_parts<'a>(parsed: &'a Message<'a>) -> Vec<MessagePart<'a>> {
    parsed
        .parts()
        .filter(|part| {
            if part.is_multipart() || part.is_message() {
                return false;
            }
            part.is_attachment() || (!part.in_text_body() && !part.in_html_body())
        })
        .collect()
}

fn format_content_type(part: &MessagePart<'_>) -> String {
    match part.content_type() {
        Some(ct) => match ct.subtype() {
            Some(sub) => format!("{}/{sub}", ct.ctype()),
            None => ct.ctype().to_string(),
        },
        None => "application/octet-stream".to_string(),
    }
}

fn attachment_filename(part: &MessagePart<'_>, index: usize) -> String {
    let raw = part
        .attachment_name()
        .map(str::to_string)
        .or_else(|| part.content_id().map(str::to_string))
        .unwrap_or_else(|| format!("attachment-{}", index + 1));
    // Strip path separators, quotes, semicolons and control characters so Content-Disposition stays safe.
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '/' | '\\' | '"' | ';'))
        .collect();
    if cleaned.trim().is_empty() || cleaned == "." || cleaned == ".." {
        format!("attachment-{}", index + 1)
    } else {
        cleaned
    }
}

fn format_header_value(value: HeaderValue<'_>, raw: &[u8]) -> String {
    match value {
        HeaderValue::Text(s) => s.to_string(),
        HeaderValue::TextList(list) => list.iter().collect::<Vec<_>>().join(", "),
        HeaderValue::Address(list) => list
            .mailboxes()
            .filter_map(|m| {
                let addr = m.address()?;
                Some(match m.name() {
                    Some(name) => format!("{name} <{addr}>"),
                    None => addr.to_string(),
                })
            })
            .collect::<Vec<_>>()
            .join(", "),
        HeaderValue::DateTime(dt) => dt.to_rfc3339(),
        HeaderValue::ContentType(ct) => {
            let mut out = match ct.subtype() {
                Some(sub) => format!("{}/{sub}", ct.ctype()),
                None => ct.ctype().to_string(),
            };
            for (k, v) in ct.attributes() {
                out.push_str(&format!("; {k}={v}"));
            }
            out
        }
        HeaderValue::Received(_) | HeaderValue::Empty => collapse_whitespace(&String::from_utf8_lossy(raw)),
    }
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn push_search(buf: &mut String, part: &str) {
    if !part.is_empty() {
        buf.push_str(part);
        buf.push(' ');
    }
}

fn push_search_capped(buf: &mut String, part: &str, max_bytes: usize) {
    if part.is_empty() || buf.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - buf.len();
    let end = part.floor_char_boundary(remaining.min(part.len()));
    buf.push_str(&part[..end]);
    buf.push(' ');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_multipart_eml() -> Vec<u8> {
        concat!(
            "From: Alice <alice@example.com>\r\n",
            "To: Bob <bob@example.com>\r\n",
            "Subject: =?UTF-8?Q?Invoice_#42?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: multipart/related; boundary=\"rel\"\r\n",
            "\r\n",
            "--rel\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n",
            "\r\n",
            "--alt\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Hello Bob, find your invoice attached.\r\n",
            "--alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Hello <b>Bob</b> <img src=\"cid:logo@ex\"></p>\r\n",
            "--alt--\r\n",
            "--rel\r\n",
            "Content-Type: image/png\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-ID: <logo@ex>\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "\r\n",
            "AQID\r\n",
            "--rel--\r\n",
            "--mix\r\n",
            "Content-Type: application/pdf; name=\"invoice.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n",
            "\r\n",
            "JVBERi0xLjQK\r\n",
            "--mix--\r\n"
        )
        .as_bytes()
        .to_vec()
    }

    #[tokio::test]
    async fn stores_searches_reloads_and_enforces_fifo_cap_on_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = MessageStore::open(Some(dir.path().to_path_buf()), 2).unwrap();

        let first = store
            .insert(
                Envelope {
                    mail_from: "a@example.com".into(),
                    rcpt_to: vec!["b@example.com".into()],
                    ..Default::default()
                },
                sample_multipart_eml(),
            )
            .await
            .unwrap();
        assert_eq!(first.subject, "Invoice #42");
        assert!(first.has_html);
        assert!(first.has_text);
        assert_eq!(first.attachments, 1);

        let html = store.get_prepared_html(&first.id).await.unwrap().unwrap();
        assert!(html.html.contains("data:image/png;base64,AQID"));

        let detail = store.get_detail(&first.id).await.unwrap().unwrap();
        let pdf_idx = detail
            .attachment_list
            .iter()
            .find(|a| a.filename == "invoice.pdf")
            .unwrap()
            .index;
        let pdf = store.get_attachment(&first.id, pdf_idx).await.unwrap().unwrap();
        assert_eq!(pdf.data, b"%PDF-1.4\n");

        // Adding two more evicts the first due to max_messages = 2.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let second = store
            .insert(Envelope::default(), b"Subject: Second\r\n\r\nhello world".to_vec())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let third = store
            .insert(Envelope::default(), b"Subject: Third\r\n\r\nneedle text".to_vec())
            .await
            .unwrap();

        let page = store.search(Some("needle"), 0, 10).await;
        assert_eq!(page.total, 1);
        assert_eq!(page.messages[0].id, third.id);
        assert!(store.get_detail(&first.id).await.unwrap().is_none());

        // Reload from disk preserves messages and read flag, and drops leftovers of deletes and interrupted writes.
        store.set_read(&second.id, true).await.unwrap();
        let orphan = dir.path().join(format!("{}.json", first.id));
        let interrupted = dir.path().join(format!("{}.eml.0badf00d.tmp", third.id));
        fs::write(&orphan, b"{}").unwrap();
        fs::write(&interrupted, b"partial").unwrap();
        let reloaded = MessageStore::open(Some(dir.path().to_path_buf()), 2).unwrap();
        let all = reloaded.search(None, 0, 10).await;
        assert_eq!(all.total, 2);
        assert_eq!(all.unread, 1);
        assert!(!orphan.exists());
        assert!(!interrupted.exists());
    }

    #[tokio::test]
    async fn a_single_part_message_has_only_its_own_body_kind() {
        let store = MessageStore::open(None, 10).unwrap();
        let single = |content_type: &str, body: &str| {
            format!(
                "From: a@example.com\r\nSubject: s\r\nContent-Type: {content_type}; charset=utf-8\r\n\r\n{body}\r\n"
            )
            .into_bytes()
        };

        let text = store
            .insert(Envelope::default(), single("text/plain", "line one\nline two"))
            .await
            .unwrap();
        let html = store
            .insert(Envelope::default(), single("text/html", "<p>hello</p>"))
            .await
            .unwrap();

        assert_eq!((text.has_html, text.has_text), (false, true));
        assert_eq!((html.has_html, html.has_text), (true, false));
    }
}
