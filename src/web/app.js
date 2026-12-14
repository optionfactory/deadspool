const PAGE_SIZE = 50;

const state = {
    query: '',
    messages: [],
    total: 0,
    unread: 0,
    selectedId: null,
    detail: null,
    activeTab: 'html',
    remoteLoaded: false,
    mobilePreview: false,
    frameUrl: '',
    rawCache: new Map(),
    clearConfirmTimer: null,
    searchTimer: null,
    freshId: null,
    smtpAddress: '',
};

const els = {
    workspace: document.getElementById('workspace'),
    inboxCount: document.getElementById('inbox-count'),
    unreadCount: document.getElementById('unread-count'),
    favicon: document.getElementById('favicon'),
    liveDot: document.getElementById('live-dot'),
    liveLabel: document.getElementById('live-label'),
    userBar: document.getElementById('user-bar'),
    userEmail: document.getElementById('user-email'),
    searchInput: document.getElementById('search-input'),
    menu: document.getElementById('menu'),
    btnMarkAllRead: document.getElementById('btn-mark-all-read'),
    btnClearAll: document.getElementById('btn-clear-all'),
    messageList: document.getElementById('message-list'),
    sidebarFooter: document.getElementById('sidebar-footer'),
    btnLoadMore: document.getElementById('btn-load-more'),
    emptyState: document.getElementById('empty-state'),
    smtpCopy: document.getElementById('smtp-copy'),
    smtpAddress: document.getElementById('smtp-address'),
    smtpRetention: document.getElementById('smtp-retention'),
    appVersion: document.getElementById('app-version'),
    detail: document.getElementById('detail'),
    btnBack: document.getElementById('btn-back'),
    detailSubject: document.getElementById('detail-subject'),
    btnToggleRead: document.getElementById('btn-toggle-read'),
    btnDownloadEml: document.getElementById('btn-download-eml'),
    detailSize: document.getElementById('detail-size'),
    btnDeleteOne: document.getElementById('btn-delete-one'),
    metaGrid: document.getElementById('meta-grid'),
    attachmentsBar: document.getElementById('attachments-bar'),
    tabs: Array.from(document.querySelectorAll('#tabs .tab')),
    htmlControls: document.getElementById('html-controls'),
    btnViewDesktop: document.getElementById('btn-view-desktop'),
    btnViewMobile: document.getElementById('btn-view-mobile'),
    remoteBanner: document.getElementById('remote-banner'),
    btnLoadRemote: document.getElementById('btn-load-remote'),
    paneHtml: document.getElementById('pane-html'),
    htmlFrame: document.getElementById('html-frame'),
    paneText: document.getElementById('pane-text'),
    textBody: document.getElementById('text-body'),
    paneHtmlSource: document.getElementById('pane-html-source'),
    htmlSourceBody: document.getElementById('html-source-body'),
    paneHeaders: document.getElementById('pane-headers'),
    envelopeTable: document.getElementById('envelope-table'),
    headersTable: document.getElementById('headers-table'),
    paneRaw: document.getElementById('pane-raw'),
    rawBody: document.getElementById('raw-body'),
};

async function apiFetch(path, options = {}) {
    const resp = await fetch(path, options);
    if (resp.status === 401) {
        window.location.href = '/login';
        throw new Error('Unauthorized');
    }
    if (!resp.ok) {
        throw new Error(`HTTP ${resp.status}`);
    }
    return resp;
}

async function loadConfig() {
    const cfg = await (await apiFetch('/api/config')).json();
    els.appVersion.textContent = cfg.version;
    state.smtpAddress = cfg.smtp_address;
    els.smtpAddress.textContent = cfg.smtp_address;
    els.smtpRetention.textContent = `Keeps the latest ${cfg.max_messages} messages.`;
    if (cfg.auth_enabled && cfg.user) {
        els.userEmail.textContent = cfg.user;
        els.userBar.hidden = false;
    }
}

async function loadMessages(append = false) {
    const offset = append ? state.messages.length : 0;
    const params = new URLSearchParams({
        offset: String(offset),
        limit: String(PAGE_SIZE),
    });
    if (state.query.trim()) {
        params.set('q', state.query.trim());
    }
    const page = await (await apiFetch(`/api/messages?${params}`)).json();
    state.total = page.total;
    state.unread = page.unread;
    state.messages = append ? state.messages.concat(page.messages) : page.messages;
    renderCounts();
    renderList();
}

function renderCounts() {
    els.inboxCount.textContent = state.total === 1 ? '1 message' : `${state.total} messages`;
    els.unreadCount.textContent = `${state.unread} unread`;
    els.unreadCount.hidden = state.unread === 0;
    els.favicon.href = state.unread === 0 ? '/favicon.svg' : '/favicon-unread.svg';
}

function formatAddress(addr) {
    return addr.name ? `${addr.name} <${addr.address}>` : addr.address;
}

function formatShortSender(list) {
    if (!list || list.length === 0) return '(no sender)';
    const first = list[0];
    return first.name || first.address;
}

function formatRecipients(list) {
    if (!list || list.length === 0) return '(no recipient)';
    return list.map((a) => a.address).join(', ');
}

function formatSize(bytes) {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatRelativeTime(iso) {
    const diffSec = Math.floor((Date.now() - new Date(iso).getTime()) / 1000);
    if (diffSec < 60) return 'just now';
    if (diffSec < 3600) return `${Math.floor(diffSec / 60)} min ago`;
    if (diffSec < 86400) return `${Math.floor(diffSec / 3600)} h ago`;
    const days = Math.floor(diffSec / 86400);
    return days === 1 ? 'yesterday' : `${days} days ago`;
}

/** Clock time today, weekday this week, day and month this year, the full date before. */
function formatListTime(iso) {
    const date = new Date(iso);
    const now = new Date();
    if (date.toDateString() === now.toDateString()) {
        return date.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    }
    if (now - date < 6 * 86400000) {
        return date.toLocaleDateString([], { weekday: 'short' });
    }
    if (date.getFullYear() === now.getFullYear()) {
        return date.toLocaleDateString([], { day: 'numeric', month: 'short' });
    }
    return date.toLocaleDateString([], { day: 'numeric', month: 'short', year: 'numeric' });
}

function formatFullDate(iso) {
    return new Date(iso).toLocaleString([], {
        weekday: 'short', day: 'numeric', month: 'short', year: 'numeric', hour: '2-digit', minute: '2-digit',
    });
}

function renderList() {
    els.messageList.replaceChildren();
    if (state.messages.length === 0) {
        const empty = document.createElement('div');
        empty.className = 'list-empty';
        empty.textContent = state.query.trim() ? 'No messages match your search.' : 'Inbox is empty.';
        els.messageList.appendChild(empty);
        els.sidebarFooter.hidden = true;
        return;
    }

    const frag = document.createDocumentFragment();
    for (const msg of state.messages) {
        const row = document.createElement('button');
        row.type = 'button';
        row.className = 'msg-row';
        row.dataset.id = msg.id;
        row.setAttribute('role', 'option');
        if (!msg.read) row.classList.add('unread');
        if (msg.id === state.freshId) row.classList.add('fresh');
        if (msg.id === state.selectedId) {
            row.classList.add('selected');
            row.setAttribute('aria-selected', 'true');
        }

        const top = document.createElement('div');
        top.className = 'msg-row-top';

        const from = document.createElement('span');
        from.className = 'msg-from';
        if (!msg.read) {
            const dot = document.createElement('span');
            dot.className = 'unread-dot';
            from.appendChild(dot);
        }
        const fromText = document.createElement('span');
        fromText.textContent = formatShortSender(msg.from);
        from.appendChild(fromText);

        const time = document.createElement('span');
        time.className = 'msg-time';
        time.textContent = formatListTime(msg.received_at);
        time.title = `${formatFullDate(msg.received_at)}, ${formatRelativeTime(msg.received_at)}`;
        top.append(from, time);

        const subject = document.createElement('div');
        subject.className = 'msg-subject';
        subject.textContent = msg.subject || '(no subject)';

        const meta = document.createElement('div');
        meta.className = 'msg-meta';
        const to = document.createElement('span');
        to.className = 'msg-to';
        to.textContent = `To: ${formatRecipients(msg.to)}`;

        const badges = document.createElement('span');
        badges.className = 'msg-badges';
        if (msg.attachments > 0) {
            const att = document.createElement('span');
            att.className = 'badge-att';
            att.textContent = String(msg.attachments);
            att.title = msg.attachments === 1 ? '1 attachment' : `${msg.attachments} attachments`;
            badges.appendChild(att);
        }

        meta.append(to, badges);
        row.append(top, subject, meta);
        row.addEventListener('click', () => selectMessage(msg.id));
        frag.appendChild(row);
    }

    els.messageList.appendChild(frag);
    state.freshId = null;
    els.sidebarFooter.hidden = state.messages.length >= state.total;
}

async function selectMessage(id) {
    state.selectedId = id;
    state.remoteLoaded = false;
    els.workspace.classList.add('showing-detail');
    renderList();

    const detail = await (await apiFetch(`/api/messages/${encodeURIComponent(id)}`)).json();
    if (state.selectedId !== id) return;
    state.detail = detail;

    if (!detail.read) {
        detail.read = true;
        updateLocalRead(id, true);
        apiFetch(`/api/messages/${encodeURIComponent(id)}`, {
            method: 'PATCH',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ read: true }),
        }).catch(() => {});
    }

    renderDetail();
}

function clearSelection() {
    state.selectedId = null;
    state.detail = null;
    state.remoteLoaded = false;
    state.frameUrl = '';
    els.htmlFrame.src = 'about:blank';
    els.detail.hidden = true;
    els.emptyState.hidden = false;
    els.workspace.classList.remove('showing-detail');
    renderList();
}

function updateLocalRead(id, read) {
    const item = state.messages.find((m) => m.id === id);
    if (item && item.read !== read) {
        item.read = read;
        state.unread = Math.max(0, state.unread + (read ? -1 : 1));
    }
    if (state.detail && state.detail.id === id) {
        state.detail.read = read;
        renderReadButton(read);
    }
    renderCounts();
    renderList();
}

function renderReadButton(read) {
    const label = read ? 'Mark unread' : 'Mark read';
    els.btnToggleRead.dataset.read = String(read);
    els.btnToggleRead.title = label;
    els.btnToggleRead.setAttribute('aria-label', label);
}

function renderDetail() {
    const d = state.detail;
    if (!d) return;

    els.emptyState.hidden = true;
    els.detail.hidden = false;
    els.detailSubject.textContent = d.subject || '(no subject)';
    renderReadButton(d.read);
    els.detailSize.textContent = formatSize(d.size);
    els.btnDownloadEml.href = `/api/messages/${encodeURIComponent(d.id)}/raw?download=1`;
    els.btnDownloadEml.download = `${d.id}.eml`;

    els.metaGrid.replaceChildren();
    const addMeta = (label, value) => {
        if (!value) return;
        const dt = document.createElement('dt');
        dt.textContent = label;
        const dd = document.createElement('dd');
        dd.textContent = value;
        els.metaGrid.append(dt, dd);
    };
    addMeta('From', d.from.map(formatAddress).join(', '));
    addMeta('To', d.to.map(formatAddress).join(', '));
    if (d.cc.length) addMeta('Cc', d.cc.map(formatAddress).join(', '));
    if (d.bcc.length) addMeta('Bcc', d.bcc.map(formatAddress).join(', '));
    if (d.reply_to.length) addMeta('Reply-To', d.reply_to.map(formatAddress).join(', '));
    addMeta('Received', formatFullDate(d.received_at));

    els.attachmentsBar.replaceChildren();
    if (d.attachment_list.length > 0) {
        for (const att of d.attachment_list) {
            const link = document.createElement('a');
            link.className = 'att-chip';
            link.href = `/api/messages/${encodeURIComponent(d.id)}/attachments/${att.index}`;
            link.download = att.filename;
            const name = document.createElement('span');
            name.textContent = att.filename;
            const size = document.createElement('span');
            size.className = 'att-size';
            size.textContent = formatSize(att.size);
            link.append(name, size);
            if (att.inline) {
                const tag = document.createElement('span');
                tag.className = 'att-inline';
                tag.textContent = 'inline';
                link.appendChild(tag);
            }
            els.attachmentsBar.appendChild(link);
        }
        els.attachmentsBar.hidden = false;
    } else {
        els.attachmentsBar.hidden = true;
    }

    // Configure visible tabs and choose default view.
    for (const tab of els.tabs) {
        const key = tab.dataset.tab;
        if (key === 'html' || key === 'html-source') {
            tab.hidden = !d.has_html;
        } else if (key === 'text') {
            tab.hidden = !d.has_text;
        } else {
            tab.hidden = false;
        }
    }

    const defaultTab = d.has_html ? 'html' : (d.has_text ? 'text' : 'headers');
    renderTextBody(d.text || '');
    els.htmlSourceBody.textContent = d.html_source || '';
    renderHeadersTables(d);
    els.rawBody.textContent = '';

    setActiveTab(defaultTab);
}

function renderTextBody(text) {
    els.textBody.replaceChildren();
    const urlPattern = /https?:\/\/[^\s<>()]+/g;
    let lastIndex = 0;
    let match;
    while ((match = urlPattern.exec(text)) !== null) {
        if (match.index > lastIndex) {
            els.textBody.appendChild(document.createTextNode(text.slice(lastIndex, match.index)));
        }
        const url = match[0];
        const a = document.createElement('a');
        a.href = url;
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        a.textContent = url;
        els.textBody.appendChild(a);
        lastIndex = match.index + url.length;
    }
    if (lastIndex < text.length) {
        els.textBody.appendChild(document.createTextNode(text.slice(lastIndex)));
    }
}

function renderHeadersTables(d) {
    els.envelopeTable.replaceChildren();
    const envRows = [
        ['MAIL FROM', d.envelope.mail_from || '<>'],
        ['RCPT TO', d.envelope.rcpt_to.join(', ') || '(none)'],
        ['Peer', d.envelope.peer || '(unknown)'],
        ['TLS', d.envelope.tls ? 'yes (STARTTLS)' : 'no'],
        ['Auth User', d.envelope.auth_user || '(none)'],
    ];
    for (const [k, v] of envRows) {
        const tr = document.createElement('tr');
        const th = document.createElement('th');
        th.textContent = k;
        const td = document.createElement('td');
        td.textContent = v;
        tr.append(th, td);
        els.envelopeTable.appendChild(tr);
    }

    els.headersTable.replaceChildren();
    for (const h of d.headers) {
        const tr = document.createElement('tr');
        const th = document.createElement('th');
        th.textContent = h.name;
        const td = document.createElement('td');
        td.textContent = h.value;
        tr.append(th, td);
        els.headersTable.appendChild(tr);
    }
}

async function setActiveTab(tab) {
    state.activeTab = tab;
    for (const btn of els.tabs) {
        btn.classList.toggle('active', btn.dataset.tab === tab);
    }
    els.paneHtml.hidden = tab !== 'html';
    els.paneText.hidden = tab !== 'text';
    els.paneHtmlSource.hidden = tab !== 'html-source';
    els.paneHeaders.hidden = tab !== 'headers';
    els.paneRaw.hidden = tab !== 'raw';
    els.htmlControls.hidden = tab !== 'html';

    const d = state.detail;
    if (!d) return;

    if (tab === 'html') {
        const remoteParam = state.remoteLoaded ? '?remote=1' : '';
        const target = `/api/messages/${encodeURIComponent(d.id)}/html${remoteParam}`;
        if (state.frameUrl !== target) {
            state.frameUrl = target;
            els.htmlFrame.src = target;
        }
        els.remoteBanner.hidden = !d.has_remote_resources || state.remoteLoaded;
    } else {
        els.remoteBanner.hidden = true;
    }

    if (tab === 'raw') {
        if (state.rawCache.has(d.id)) {
            els.rawBody.textContent = state.rawCache.get(d.id);
        } else {
            els.rawBody.textContent = 'Loading...';
            const raw = await (await apiFetch(`/api/messages/${encodeURIComponent(d.id)}/raw`)).text();
            state.rawCache.set(d.id, raw);
            if (state.selectedId === d.id && state.activeTab === 'raw') {
                els.rawBody.textContent = raw;
            }
        }
    }
}

function connectEvents() {
    const source = new EventSource('/api/events');
    source.onopen = () => {
        els.liveDot.className = 'live-dot connected';
        els.liveLabel.textContent = 'Live';
        loadMessages(false);
    };
    source.onerror = () => {
        els.liveDot.className = 'live-dot reconnecting';
        els.liveLabel.textContent = 'Reconnecting';
        // the browser stops retrying after a non-200 answer: a 401 or a proxy's 502 while the server restarts
        if (source.readyState === EventSource.CLOSED) {
            setTimeout(async () => {
                await apiFetch('/api/config').catch(() => {});
                connectEvents();
            }, 5000);
        }
    };
    source.onmessage = (event) => {
        const msg = JSON.parse(event.data);
        if (msg.type === 'new') {
            if (!state.query.trim()) {
                state.freshId = msg.message.id;
                if (!state.messages.some((m) => m.id === msg.message.id)) {
                    state.messages.unshift(msg.message);
                }
                state.total = msg.total;
                state.unread = msg.unread;
                renderCounts();
                renderList();
            } else {
                loadMessages(false);
            }
        } else if (msg.type === 'updated') {
            state.unread = msg.unread;
            if (!state.query.trim()) state.total = msg.total;
            const item = state.messages.find((m) => m.id === msg.id);
            if (item) item.read = msg.read;
            if (state.detail && state.detail.id === msg.id) {
                state.detail.read = msg.read;
                renderReadButton(msg.read);
            }
            renderCounts();
            renderList();
        } else if (msg.type === 'deleted') {
            const idx = state.messages.findIndex((m) => m.id === msg.id);
            if (idx !== -1) {
                state.messages.splice(idx, 1);
            }
            state.unread = msg.unread;
            if (!state.query.trim()) {
                state.total = msg.total;
            } else if (idx !== -1) {
                state.total = Math.max(0, state.total - 1);
            }
            state.rawCache.delete(msg.id);
            if (state.selectedId === msg.id) {
                clearSelection();
            } else {
                renderCounts();
                renderList();
            }
        } else if (msg.type === 'cleared') {
            state.messages = [];
            state.total = 0;
            state.unread = 0;
            state.rawCache.clear();
            clearSelection();
            renderCounts();
        } else if (msg.type === 'all_read') {
            for (const m of state.messages) m.read = true;
            state.unread = 0;
            if (!state.query.trim()) state.total = msg.total;
            if (state.detail) {
                state.detail.read = true;
                renderReadButton(true);
            }
            renderCounts();
            renderList();
        } else if (msg.type === 'resync') {
            loadMessages(false);
        }
    };
}

// Wire controls.
els.searchInput.addEventListener('input', () => {
    clearTimeout(state.searchTimer);
    state.searchTimer = setTimeout(() => {
        state.query = els.searchInput.value;
        loadMessages(false);
    }, 150);
});

els.btnLoadMore.addEventListener('click', () => loadMessages(true));

els.btnMarkAllRead.addEventListener('click', async () => {
    els.menu.open = false;
    await apiFetch('/api/messages/mark-all-read', { method: 'POST' });
});

els.btnClearAll.addEventListener('click', async () => {
    if (!els.btnClearAll.classList.contains('confirming')) {
        els.btnClearAll.classList.add('confirming');
        els.btnClearAll.textContent = 'Click again to clear';
        clearTimeout(state.clearConfirmTimer);
        state.clearConfirmTimer = setTimeout(() => {
            els.btnClearAll.classList.remove('confirming');
            els.btnClearAll.textContent = 'Clear all';
        }, 4000);
        return;
    }
    clearTimeout(state.clearConfirmTimer);
    els.btnClearAll.classList.remove('confirming');
    els.btnClearAll.textContent = 'Clear all';
    els.menu.open = false;
    await apiFetch('/api/messages', { method: 'DELETE' });
});

document.addEventListener('click', (e) => {
    if (els.menu.open && !els.menu.contains(e.target)) els.menu.open = false;
});
// a click inside the email iframe never reaches this document, but it takes the focus away from it
window.addEventListener('blur', () => {
    els.menu.open = false;
});

els.smtpCopy.addEventListener('click', async () => {
    try {
        await navigator.clipboard.writeText(state.smtpAddress);
        els.smtpCopy.classList.add('copied');
        els.smtpCopy.title = 'Copied';
        setTimeout(() => {
            els.smtpCopy.classList.remove('copied');
            els.smtpCopy.title = 'Copy the SMTP address';
        }, 1500);
    } catch {
        // without a secure context there is no clipboard API: select the address for a manual copy
        const range = document.createRange();
        range.selectNodeContents(els.smtpAddress);
        const selection = window.getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
    }
});

els.btnBack.addEventListener('click', () => {
    els.workspace.classList.remove('showing-detail');
});

els.btnToggleRead.addEventListener('click', async () => {
    if (!state.detail) return;
    const next = !state.detail.read;
    await apiFetch(`/api/messages/${encodeURIComponent(state.detail.id)}`, {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ read: next }),
    });
    updateLocalRead(state.detail.id, next);
});

els.btnDeleteOne.addEventListener('click', async () => {
    if (!state.detail) return;
    const id = state.detail.id;
    await apiFetch(`/api/messages/${encodeURIComponent(id)}`, { method: 'DELETE' });
    clearSelection();
});

for (const tab of els.tabs) {
    tab.addEventListener('click', () => setActiveTab(tab.dataset.tab));
}

els.btnViewDesktop.addEventListener('click', () => {
    state.mobilePreview = false;
    els.htmlFrame.classList.remove('mobile');
    els.btnViewDesktop.setAttribute('aria-pressed', 'true');
    els.btnViewMobile.setAttribute('aria-pressed', 'false');
});

els.btnViewMobile.addEventListener('click', () => {
    state.mobilePreview = true;
    els.htmlFrame.classList.add('mobile');
    els.btnViewDesktop.setAttribute('aria-pressed', 'false');
    els.btnViewMobile.setAttribute('aria-pressed', 'true');
});

els.btnLoadRemote.addEventListener('click', () => {
    if (!state.detail) return;
    state.remoteLoaded = true;
    els.remoteBanner.hidden = true;
    const target = `/api/messages/${encodeURIComponent(state.detail.id)}/html?remote=1`;
    state.frameUrl = target;
    els.htmlFrame.src = target;
});

document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && els.menu.open) {
        els.menu.open = false;
        return;
    }
    const typing = document.activeElement === els.searchInput;
    if (e.key === '/' && !typing) {
        e.preventDefault();
        els.searchInput.focus();
        return;
    }
    if (e.key === 'Escape' && typing) {
        els.searchInput.value = '';
        els.searchInput.blur();
        if (state.query !== '') {
            state.query = '';
            loadMessages(false);
        }
        return;
    }
    if (typing || state.messages.length === 0) return;

    if (e.key === 'j' || e.key === 'ArrowDown') {
        e.preventDefault();
        const idx = state.messages.findIndex((m) => m.id === state.selectedId);
        const next = state.messages[Math.min(state.messages.length - 1, idx + 1)];
        if (next) selectMessage(next.id);
    } else if (e.key === 'k' || e.key === 'ArrowUp') {
        e.preventDefault();
        const idx = state.messages.findIndex((m) => m.id === state.selectedId);
        const prev = state.messages[Math.max(0, idx <= 0 ? 0 : idx - 1)];
        if (prev) selectMessage(prev.id);
    }
});

// Boot: the list loads when the event stream opens, so no message slips between the two.
await loadConfig();
connectEvents();
