use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OpenFlags};
use tokio::sync::mpsc as tokio_mpsc;
use whatsapp_rust::bot::{Bot, BotHandle};
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::types::events::{Event, EventHandler};
use whatsapp_rust::{Client, wacore::store::DevicePropsOverride};

use super::contacts::{LidDirectory, lookup_lid_pn, normalize_bare_jid, phone_digits_from_jid};
use super::early_events::EarlyEvents;
use super::keyring;
use super::link_watch::{CHECK_INTERVAL, LinkWatch, Verdict};
use super::models::{ChatListItem, MessageItem, NewContact};
use super::read_sync::ReadSync;
use super::store::Store;
use crate::diagnostics::protocol_summary;

#[derive(Clone, Debug, PartialEq)]
pub enum LinkStatus {
    Welcome,
    Starting,
    QrCode { qr_image_path: Option<String> },
    Connecting,
    Syncing,
    Connected,
    Disconnected { reason: String },
    Failed(String),
}

impl LinkStatus {
    pub fn log_label(&self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::Starting => "starting",
            Self::QrCode { .. } => "qr_code",
            Self::Connecting => "connecting",
            Self::Syncing => "syncing",
            Self::Connected => "connected",
            Self::Disconnected { .. } => "disconnected",
            Self::Failed(_) => "failed",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum Command {
    Start,
    OpenChat { jid: String, generation: u64 },
    LoadOlderMessages { jid: String, before_ts: i64, generation: u64 },
    SendText { jid: String, text: String },
    ContactsSyncCompleted { session: u64, ok: bool },
    HistoryContactsDecoded {
        session: u64,
        lid_pairs: Vec<(String, String)>,
        pushnames: Vec<(String, String)>,
    },
    Logout,
    Shutdown,
}

#[derive(Debug)]
pub enum BackendEvent {
    LinkStatusChanged(LinkStatus),
    ChatsUpdated(Vec<ChatListItem>),
    MessagesLoaded {
        jid: String,
        generation: u64,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    OlderMessagesLoaded {
        jid: String,
        generation: u64,
        messages: Vec<MessageItem>,
        older_available: bool,
    },
    SyncProgress {
        total: i32,
        completed: i32,
    },
    Error(String),
}

pub struct BackendHandle {
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
    event_rx: mpsc::Receiver<BackendEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl BackendHandle {
    pub fn spawn(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();
        let worker_cmd_tx = cmd_tx.clone();

        let thread = std::thread::Builder::new()
            .name("prosa-worker".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    let mut worker = Worker::new(worker_cmd_tx, event_tx, wake);
                    worker.run(cmd_rx).await;
                });
            })
            .expect("failed to spawn worker thread");

        Self {
            cmd_tx,
            event_rx,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Result<BackendEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BackendHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WorkerEventBridge {
    tx: tokio_mpsc::UnboundedSender<(u64, Arc<Event>)>,
    session: u64,
}

impl EventHandler for WorkerEventBridge {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.tx.send((self.session, event));
    }
}

struct Worker {
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
    event_tx: mpsc::Sender<BackendEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    store: Option<Store>,
    bot_handle: Option<BotHandle>,
    client: Option<Arc<Client>>,
    lid_dir: LidDirectory,
    contacts_syncing: bool,
    session_gen: u64,
    qr_gen: u64,
    current_qr_path: Option<PathBuf>,
    link_watch: LinkWatch,
    early_events: EarlyEvents,
    read_sync: ReadSync,
    connected: bool,
    open_chat: Option<(String, u64)>,
}

impl Worker {
    fn new(
        cmd_tx: tokio_mpsc::UnboundedSender<Command>,
        event_tx: mpsc::Sender<BackendEvent>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            cmd_tx,
            event_tx,
            wake,
            store: None,
            bot_handle: None,
            client: None,
            lid_dir: LidDirectory::default(),
            contacts_syncing: false,
            session_gen: 0,
            qr_gen: 0,
            current_qr_path: None,
            link_watch: LinkWatch::default(),
            early_events: EarlyEvents::default(),
            read_sync: ReadSync::default(),
            connected: false,
            open_chat: None,
        }
    }

    fn emit(&self, event: BackendEvent) {
        if let BackendEvent::LinkStatusChanged(ref status) = event {
            tracing::info!(status = status.log_label(), "Link status changed");
        }
        let _ = self.event_tx.send(event);
        (self.wake)();
    }

    async fn run(&mut self, mut cmd_rx: tokio_mpsc::UnboundedReceiver<Command>) {
        let (wa_tx, mut wa_rx) = tokio_mpsc::unbounded_channel::<(u64, Arc<Event>)>();

        if has_valid_paired_session() {
            self.start_session(&wa_tx).await;
        } else {
            cleanup_stale_unpaired();
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Welcome));
        }

        let mut tick = tokio::time::interval(CHECK_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        Command::Start => {
                            self.start_session(&wa_tx).await;
                        }
                        Command::OpenChat { jid, generation } => {
                            self.handle_open_chat(jid, generation);
                        }
                        Command::LoadOlderMessages { jid, before_ts, generation } => {
                            self.handle_load_older(jid, before_ts, generation);
                        }
                        Command::SendText { .. } => {}
                        Command::ContactsSyncCompleted { session, ok } => {
                            if session == self.session_gen {
                                self.contacts_syncing = false;
                                if ok {
                                    if let Some(ref store) = self.store {
                                        let _ = store.set_meta("contacts_synced_v1", "complete");
                                    }
                                    tracing::info!("Contact app-state sync completed");
                                }
                            }
                        }
                        Command::HistoryContactsDecoded {
                            session,
                            lid_pairs,
                            pushnames,
                        } => {
                            if session == self.session_gen {
                                self.apply_history_contacts(lid_pairs, pushnames);
                            }
                        }
                        Command::Logout => {
                            self.reset_session("Signed out.").await;
                        }
                        Command::Shutdown => {
                            self.shutdown_session().await;
                            break;
                        }
                    }
                }
                wa_event = wa_rx.recv() => {
                    if let Some((session, event)) = wa_event {
                        if session == self.session_gen {
                            self.handle_wa_event(event).await;
                        }
                    }
                }
                _ = tick.tick() => {
                    self.check_link_health().await;
                }
            }
        }
    }

    async fn start_session(&mut self, wa_tx: &tokio_mpsc::UnboundedSender<(u64, Arc<Event>)>) {
        if self.bot_handle.is_some() {
            return;
        }
        self.session_gen = self.session_gen.wrapping_add(1);
        self.connected = false;
        self.link_watch = LinkWatch::default();
        self.early_events = EarlyEvents::default();
        self.read_sync = ReadSync::default();
        self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Starting));

        let msg_path = messages_db_path();
        let key = match keyring::get_or_create_key(&msg_path) {
            Ok(key) => key,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Keyring access failed");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    err.to_string(),
                )));
                return;
            }
        };

        let store = match Store::open(&msg_path, &key) {
            Ok(store) => store,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Encrypted store open failed");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not unlock local database.".to_string(),
                )));
                return;
            }
        };

        let device_path = device_db_path();
        if let Some(parent) = device_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let device_store = match SqliteStore::open(&device_path.to_string_lossy()).await {
            Ok(s) => s,
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "Device store open failed");
                let _ = store.close();
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not open device session store.".to_string(),
                )));
                return;
            }
        };

        let bot = Bot::builder()
            .with_backend(device_store)
            .with_device_props(
                DevicePropsOverride::new()
                    .with_os("Prosa")
                    .with_platform_type(
                        whatsapp_rust::waproto::whatsapp::device_props::PlatformType::Desktop,
                    ),
            )
            .with_event_handler(WorkerEventBridge {
                tx: wa_tx.clone(),
                session: self.session_gen,
            })
            .build()
            .await;

        match bot {
            Ok(bot) => {
                let handle = bot.spawn();
                self.client = Some(handle.client());
                self.bot_handle = Some(handle);
                self.lid_dir = LidDirectory::load(&store);
                self.contacts_syncing = false;
                self.store = Some(store);
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connecting));
            }
            Err(err) => {
                let summary = protocol_summary(&err.to_string()).into_owned();
                tracing::error!(reason = %summary, "WhatsApp client build failed");
                let _ = store.close();
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                    "Could not start WhatsApp client.".to_string(),
                )));
            }
        }
    }

    async fn handle_wa_event(&mut self, event: Arc<Event>) {
        match &*event {
            Event::PairingQrCode(qr) => {
                self.qr_gen = self.qr_gen.wrapping_add(1);
                let new_path = generate_qr_png(&qr.code, self.qr_gen);
                self.clear_qr_file();
                self.current_qr_path = new_path.clone();
                let qr_image_path = new_path.map(|p| p.to_string_lossy().to_string());
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::QrCode {
                    qr_image_path,
                }));
            }
            Event::PairSuccess(_) => {
                self.clear_qr_file();
                tracing::info!("Device paired");
            }
            Event::PairError(err) => {
                let summary = protocol_summary(&err.error);
                tracing::error!(reason = %summary, "Pairing failed");
                self.emit(BackendEvent::Error("Pairing failed. Please try again.".to_string()));
            }
            Event::Connected(_) => {
                self.connected = true;
                self.clear_qr_file();
                self.maybe_sync_contacts();
                let chats = self
                    .store
                    .as_ref()
                    .map(Store::get_chat_list)
                    .unwrap_or_default();
                if chats.is_empty() {
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Syncing));
                } else {
                    self.emit(BackendEvent::ChatsUpdated(chats));
                    self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
                }
            }
            Event::Disconnected(_) => {
                self.connected = false;
                tracing::warn!("Connection dropped; automatic reconnect active");
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Disconnected {
                    reason: "Connection lost. Reconnecting...".to_string(),
                }));
            }
            Event::ConnectFailure(fail) => {
                let summary = protocol_summary(&format!("{:?}", fail.reason));
                tracing::error!(reason = %summary, "Connect failure");
                self.reset_session("Session expired. Please pair again.").await;
            }
            Event::LoggedOut(_) => {
                tracing::warn!("Session logged out");
                self.reset_session("Session expired. Please pair again.").await;
            }
            Event::StreamReplaced(_) => {
                tracing::warn!("Stream replaced by another connection");
                self.reset_session("Another device connected with this session.")
                    .await;
            }
            Event::TemporaryBan(_) => {
                tracing::warn!("Temporary ban reported by server");
                self.reset_session("Account temporarily restricted.").await;
            }
            Event::OfflineSyncPreview(preview) => {
                tracing::info!(
                    total = preview.total,
                    messages = preview.messages,
                    "Offline sync preview"
                );
                self.emit(BackendEvent::SyncProgress {
                    total: preview.total,
                    completed: 0,
                });
            }
            Event::OfflineSyncCompleted(done) => {
                tracing::info!(count = done.count, "Offline sync completed");
                if let Some(ref store) = self.store {
                    let chats = store.get_chat_list();
                    self.emit(BackendEvent::ChatsUpdated(chats));
                }
                self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Connected));
            }
            Event::ContactUpdate(update) => {
                self.handle_contact_update(update).await;
            }
            Event::ContactNumberChanged(changed) => {
                self.handle_contact_number_changed(changed);
            }
            Event::HistorySync(lazy_sync) => {
                let lazy = (**lazy_sync).clone();
                let session = self.session_gen;
                let cmd_tx = self.cmd_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let Ok(raw) = lazy.decompress() else {
                        return;
                    };
                    let Ok(history) = whatsapp_rust::waproto::codec::history_sync_decode(&raw[..])
                    else {
                        return;
                    };
                    let lid_pairs: Vec<(String, String)> = history
                        .phone_number_to_lid_mappings
                        .iter()
                        .filter_map(|m| Some((m.lid_jid.clone()?, m.pn_jid.clone()?)))
                        .collect();
                    let pushnames: Vec<(String, String)> = history
                        .pushnames
                        .iter()
                        .filter_map(|p| Some((p.id.clone()?, p.pushname.clone()?)))
                        .collect();
                    if !lid_pairs.is_empty() || !pushnames.is_empty() {
                        let _ = cmd_tx.send(Command::HistoryContactsDecoded {
                            session,
                            lid_pairs,
                            pushnames,
                        });
                    }
                });
            }
            _ => {}
        }
    }

    fn maybe_sync_contacts(&mut self) {
        if self.contacts_syncing {
            return;
        }
        let already_synced = self
            .store
            .as_ref()
            .and_then(|s| s.get_meta("contacts_synced_v1"))
            .is_some();
        if already_synced {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.contacts_syncing = true;
        let session = self.session_gen;
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            use whatsapp_rust::wacore::appstate::patch_decode::WAPatchName;
            let ok = match client
                .resync_app_state_collection(WAPatchName::CriticalUnblockLow)
                .await
            {
                Ok(report) => report.synced.contains(&WAPatchName::CriticalUnblockLow),
                Err(err) => {
                    let summary = protocol_summary(&err.to_string());
                    tracing::warn!(reason = %summary, "Contact app-state sync failed");
                    false
                }
            };
            let _ = cmd_tx.send(Command::ContactsSyncCompleted { session, ok });
        });
    }

    async fn handle_contact_update(&mut self, update: &whatsapp_rust::types::events::ContactUpdate) {
        let Some(ref store) = self.store else {
            return;
        };
        if let (Some(lid), Some(pn)) = (
            update.action.lid_jid.as_deref(),
            update.action.pn_jid.as_deref(),
        ) {
            self.lid_dir
                .learn_pair(store, &mut self.early_events, lid, pn);
        }

        let canonical = match self
            .lid_dir
            .fast_resolve(store, &mut self.early_events, &update.jid, None)
        {
            Ok(jid) => jid,
            Err(lid_jid) => {
                if let Some(client) = self.client.clone() {
                    if let Some((lid, pn)) = lookup_lid_pn(&client, &lid_jid).await {
                        if let Some(ref store) = self.store {
                            self.lid_dir
                                .learn_pair(store, &mut self.early_events, &lid, &pn);
                        }
                        pn
                    } else {
                        normalize_bare_jid(&lid_jid.to_string())
                    }
                } else {
                    normalize_bare_jid(&lid_jid.to_string())
                }
            }
        };

        let Some(ref store) = self.store else {
            return;
        };
        let full_name = update
            .action
            .full_name
            .clone()
            .or_else(|| update.action.first_name.clone())
            .filter(|name| !name.is_empty());
        let first_name = update
            .action
            .first_name
            .clone()
            .filter(|first| !first.is_empty());

        let _ = store.upsert_contact(&NewContact {
            jid: canonical.clone(),
            full_name,
            first_name,
            push_name: None,
            phone_number: phone_digits_from_jid(&canonical),
            saved: true,
        });

        let chats = store.get_chat_list();
        if !chats.is_empty() {
            self.emit(BackendEvent::ChatsUpdated(chats));
        }
    }

    fn handle_contact_number_changed(
        &mut self,
        changed: &whatsapp_rust::types::events::ContactNumberChanged,
    ) {
        let Some(ref store) = self.store else {
            return;
        };
        let old_pn = changed.old_jid.to_non_ad().to_string();
        let new_pn = changed.new_jid.to_non_ad().to_string();
        if let Some(ref old_lid) = changed.old_lid {
            let lid = old_lid.to_non_ad().to_string();
            self.lid_dir
                .learn_pair(store, &mut self.early_events, &lid, &old_pn);
        }
        if let Some(ref new_lid) = changed.new_lid {
            let lid = new_lid.to_non_ad().to_string();
            self.lid_dir
                .learn_pair(store, &mut self.early_events, &lid, &new_pn);
        }
        let chats = store.get_chat_list();
        if !chats.is_empty() {
            self.emit(BackendEvent::ChatsUpdated(chats));
        }
    }

    fn apply_history_contacts(
        &mut self,
        lid_pairs: Vec<(String, String)>,
        pushnames: Vec<(String, String)>,
    ) {
        let Some(ref store) = self.store else {
            return;
        };
        let mut learned = 0usize;
        for (lid, pn) in &lid_pairs {
            if self
                .lid_dir
                .learn_pair(store, &mut self.early_events, lid, pn)
                .is_some()
            {
                learned += 1;
            }
        }
        let mut saved_pushnames = 0usize;
        for (raw_jid, push_name) in &pushnames {
            let canonical = self.lid_dir.canonical_str(raw_jid);
            if store.upsert_push_name(&canonical, push_name).is_ok() {
                saved_pushnames += 1;
            }
        }
        tracing::info!(
            lid_mappings = learned,
            pushnames = saved_pushnames,
            "Synced contacts from history chunk"
        );
        let chats = store.get_chat_list();
        if !chats.is_empty() {
            self.emit(BackendEvent::ChatsUpdated(chats));
        }
    }

    fn handle_open_chat(&mut self, jid: String, generation: u64) {
        self.open_chat = Some((jid.clone(), generation));
        let Some(ref store) = self.store else {
            return;
        };
        let messages = store.get_recent_messages(&jid, 14);
        let total = store.count_messages(&jid);
        let older_available = total > messages.len() as i64;
        self.emit(BackendEvent::MessagesLoaded {
            jid,
            generation,
            messages,
            older_available,
        });
    }

    fn handle_load_older(&self, jid: String, before_ts: i64, generation: u64) {
        let Some(ref store) = self.store else {
            return;
        };
        let messages = store.get_messages_before(&jid, before_ts, 40);
        let total = store.count_messages(&jid);
        let older_available = messages
            .first()
            .map(|_| total > messages.len() as i64)
            .unwrap_or(false);
        self.emit(BackendEvent::OlderMessagesLoaded {
            jid,
            generation,
            messages,
            older_available,
        });
    }

    async fn check_link_health(&mut self) {
        if !self.connected {
            return;
        }
        let frames = self
            .client
            .as_ref()
            .map(|c| c.stats().frames_received);
        let socket_connected = self
            .client
            .as_ref()
            .is_some_and(|c| c.is_socket_connected());
        let verdict = self.link_watch.check(
            Instant::now(),
            SystemTime::now(),
            frames,
            socket_connected,
        );
        let Some(client) = self.client.clone() else {
            return;
        };
        match verdict {
            Verdict::Healthy => {}
            Verdict::Slept(gap) => {
                tracing::info!(seconds = gap.as_secs(), "Link resumed after sleep; reconnecting");
                client.reconnect().await;
            }
            Verdict::Silent(quiet) => {
                tracing::warn!(seconds = quiet.as_secs(), "Link silent; reconnecting");
                client.reconnect().await;
            }
            Verdict::SocketLost => {
                tracing::warn!("Socket lost while connected; reconnecting");
                client.reconnect().await;
            }
        }
    }

    async fn reset_session(&mut self, message: &str) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.connected = false;
        self.clear_qr_file();

        if let Some(client) = self.client.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), client.logout()).await;
        }
        if let Some(handle) = self.bot_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
        }
        if let Some(store) = self.store.take() {
            let _ = store.close();
        }

        remove_session_files_with_retry().await;
        let _ = keyring::delete_key();
        tracing::info!("Session and databases cleared");

        if message.is_empty() {
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Welcome));
        } else {
            self.emit(BackendEvent::LinkStatusChanged(LinkStatus::Failed(
                message.to_string(),
            )));
        }
    }

    async fn shutdown_session(&mut self) {
        self.connected = false;
        self.clear_qr_file();
        self.client.take();
        if let Some(handle) = self.bot_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), handle.shutdown()).await;
        }
        if let Some(store) = self.store.take() {
            let _ = store.close();
        }
    }

    fn clear_qr_file(&mut self) {
        if let Some(path) = self.current_qr_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn base_dir() -> PathBuf {
    let base = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Prosa");
    let _ = std::fs::create_dir_all(&base);
    base
}

pub fn device_db_path() -> PathBuf {
    base_dir().join("device.db")
}

pub fn messages_db_path() -> PathBuf {
    base_dir().join("messages.db")
}

fn has_valid_paired_session() -> bool {
    let device_path = device_db_path();
    if !device_path.exists() || !keyring::has_key() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(&device_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    conn.query_row("SELECT pn FROM device LIMIT 1", [], |row| {
        row.get::<_, String>(0)
    })
    .map(|pn| !pn.is_empty())
    .unwrap_or(false)
}

fn cleanup_stale_unpaired() {
    let device_path = device_db_path();
    let msg_path = messages_db_path();
    if device_path.exists() && !has_valid_paired_session() {
        remove_db_files(&device_path);
        remove_db_files(&msg_path);
        let _ = keyring::delete_key();
        tracing::info!("Cleared stale unpaired session");
    }
}

fn remove_db_files(path: &Path) {
    let base = path.to_string_lossy();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{base}{suffix}"));
    }
}

async fn remove_session_files_with_retry() {
    let paths = [device_db_path(), messages_db_path()];
    for _ in 0..15 {
        let mut remaining = false;
        for path in &paths {
            let base = path.to_string_lossy();
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let candidate = format!("{base}{suffix}");
                if Path::new(&candidate).exists() && std::fs::remove_file(&candidate).is_err() {
                    remaining = true;
                }
            }
        }
        if !remaining {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    tracing::warn!("Some session files could not be removed after retries");
}

fn generate_qr_png(data: &str, qr_gen: u64) -> Option<PathBuf> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let img = code
        .render::<image::Luma<u8>>()
        .min_dimensions(400, 400)
        .dark_color(image::Luma([0u8]))
        .light_color(image::Luma([255u8]))
        .build();

    let path = std::env::temp_dir().join(format!("prosa_qr_{qr_gen}.png"));
    img.save(&path).ok()?;
    Some(path)
}
