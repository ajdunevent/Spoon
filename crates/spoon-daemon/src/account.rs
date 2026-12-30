//! One signed-in account: its sync loop and `net.dunevent.Spoon.Account`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use matrix_sdk::notification_settings::{IsEncrypted, IsOneToOne, RoomNotificationMode};
use matrix_sdk::ruma::api::client::authenticated_media::get_media_preview;
use matrix_sdk::ruma::api::client::discovery::get_authorization_server_metadata::v1::{
    AccountManagementActionData, DeviceDeleteData,
};
use matrix_sdk::ruma::api::client::uiaa::{
    AuthData, MatrixUserIdentifier, Password, UserIdentifier,
};
use matrix_sdk::ruma::push::{PredefinedOverrideRuleId, RuleKind};
use matrix_sdk::send_queue::LocalEchoContent;
use matrix_sdk::{Client, SessionChange};
use matrix_sdk_ui::room_list_service::State as ListState;
use matrix_sdk_ui::sync_service::{State as SyncState, SyncService};
use spoon_dbus::{ACCOUNT_API_VERSION, ACCOUNT_PATH_PREFIX, Dict, marks, state};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use zbus::message::Header;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath};

use crate::activity::Activity;
use crate::call::{self, Calls};
use crate::encryption::{self, Encryption};
use crate::i18n::gettext;
use crate::items::put;
use crate::notify::{self, Notifier};
use crate::problem::{failed, plain};
use crate::rooms::{OpenRooms, Pages, RoomList, Rooms, close_all};
use crate::secrets::{Secrets, Session, StoredAccount};
use crate::settings::Settings;
use crate::{access, media};

/// The wait before trying again after an error doubles between these.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// The SDK starts a failed sync again by itself, at once if the server can be
/// reached. If it fails for another reason, that would go on for ever, and use
/// up the battery and mobile data. More often than this in [`OFTEN_IN`], it
/// has to wait.
const OFTEN: usize = 8;
const OFTEN_IN: Duration = Duration::from_secs(600);
/// How long, in minutes. Then the last one, until it has worked for
/// [`OFTEN_IN`].
const WAITS: [u64; 8] = [1, 1, 2, 3, 5, 8, 13, 21];
/// Opening a window or another network ends a wait, but not more often.
const SOONEST: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Brake {
    /// When the sync started without being asked to here.
    starts: VecDeque<Instant>,
    /// How many waits there were.
    waits: usize,
}

impl Brake {
    /// It failed, and started by itself. How long to wait instead, if at all.
    fn started(&mut self, now: Instant) -> Option<Duration> {
        self.starts.push_back(now);
        self.starts.retain(|t| now - *t < OFTEN_IN);
        if self.waits == 0 && self.starts.len() <= OFTEN {
            return None;
        }
        let minutes = WAITS[self.waits.min(WAITS.len() - 1)];
        self.waits += 1;
        Some(Duration::from_secs(minutes * 60))
    }
}

/// How long an account that was just added raises no notifications.
const QUIET: Duration = Duration::from_secs(30);

/// What every account needs from the daemon.
#[derive(Clone)]
pub struct Shared {
    pub bus: zbus::Connection,
    pub secrets: Arc<Secrets>,
    pub activity: Arc<Activity>,
    pub settings: Arc<Settings>,
}

enum Command {
    /// The connection may have died without anyone noticing.
    Restart,
    /// Syncing kept failing, and may work now.
    TryNow,
    Stop,
}

pub struct Account {
    pub id: String,
    pub added: u64,
    pub user_id: String,
    pub path: OwnedObjectPath,
    pub list: RoomList,
    client: Client,
    bus: zbus::Connection,
    commands: mpsc::Sender<Command>,
    open: OpenRooms,
    calls: Calls,
    sync: JoinHandle<()>,
    tasks: JoinSet<()>,
    notifier: Notifier,
}

impl Account {
    /// Puts the account on the bus and starts syncing. `new`: it was only
    /// just added.
    pub async fn start(
        shared: &Shared,
        client: Client,
        stored: StoredAccount,
        new: bool,
    ) -> anyhow::Result<Self> {
        let bus = &shared.bus;
        let (id, added) = (stored.id.clone(), stored.added);
        let user_id = stored.session.meta().user_id.to_string();
        let path = ObjectPath::try_from(format!("{ACCOUNT_PATH_PREFIX}/{id}"))?;

        let list = RoomList::default();
        list.fill(&client).await;
        let service = SyncService::builder(client.clone())
            .with_offline_mode()
            .build()
            .await?;
        let open = OpenRooms::default();
        let files = crate::login::account_dir(&id).join("attached");
        tokio::spawn(crate::attached::tidy(client.clone(), files.clone()));
        let calls = Calls::default();
        let pages = Pages::default();

        // The account last: whoever sees it can already use the rest.
        let server = bus.object_server();
        server
            .at(
                &path,
                Rooms {
                    list: list.clone(),
                    client: client.clone(),
                    settings: shared.settings.clone(),
                    bus: bus.clone(),
                    path: path.clone(),
                    service: service.room_list_service(),
                    open: open.clone(),
                    calls: calls.clone(),
                    pages: pages.clone(),
                    new_chats: Default::default(),
                    files: files.clone(),
                },
            )
            .await?;
        let mut tasks = encryption::start(bus, &client, &path).await?;
        server
            .at(
                &path,
                AccountInterface {
                    client: client.clone(),
                    user_id: user_id.clone(),
                    device_id: stored.session.meta().device_id.to_string(),
                    homeserver: client.homeserver().to_string(),
                    status: Status::new(state::CONNECTING, ""),
                    settings: shared.settings.clone(),
                },
            )
            .await?;

        // Before the first sync.
        let updates = client.subscribe_to_all_room_updates();
        let had = crate::rooms::known(&client).await;
        let (commands, received) = mpsc::channel(4);
        let sync = tokio::spawn(keep_syncing(
            service,
            client.clone(),
            shared.clone(),
            stored,
            path.clone(),
            received,
        ));
        let notifier = Notifier {
            bus: bus.clone(),
            client: client.clone(),
            activity: shared.activity.clone(),
            settings: shared.settings.clone(),
            account: path.to_string(),
            shown: Arc::default(),
        };
        notifier.recall(list.ids());
        notify::account_came();
        tasks.spawn(crate::rooms::refill(client.clone()));
        tasks.spawn(crate::rooms::follow_typing(
            client.clone(),
            bus.clone(),
            path.clone(),
        ));
        tasks.spawn(crate::own::follow(
            client.clone(),
            bus.clone(),
            path.clone(),
        ));
        tasks.spawn(crate::used::follow(
            client.clone(),
            bus.clone(),
            path.clone(),
        ));
        {
            let (activity, path) = (shared.activity.clone(), path.to_string());
            let viewing =
                move |room: &matrix_sdk::ruma::RoomId| activity.is_viewing(&path, room.as_str());
            let (client, replies) = (client.clone(), list.replies.clone());
            tasks.spawn(crate::replies::follow(client, replies, viewing));
        }
        tasks.spawn(crate::ring::follow(
            client.clone(),
            list.clone(),
            notifier.clone(),
        ));
        tasks.spawn(watch_sessions(
            client.clone(),
            bus.clone(),
            user_id.clone(),
            new,
        ));
        tasks.spawn(crate::rooms::fill_gaps(client.clone(), pages, updates, had));
        let quiet = if new { QUIET } else { Duration::ZERO };
        tasks.spawn(list.clone().follow(
            client.clone(),
            path.clone(),
            notifier.clone(),
            Instant::now() + quiet,
        ));
        {
            let (bus, open, calls) = (bus.clone(), open.clone(), calls.clone());
            let mut window = shared.activity.window();
            let opened = commands.clone();
            tasks.spawn(async move {
                while window.changed().await.is_ok() {
                    if *window.borrow_and_update() {
                        let _ = opened.try_send(Command::TryNow);
                    } else {
                        call::leave_all(&calls).await;
                        close_all(&bus, &open).await;
                    }
                }
            });
        }
        Ok(Self {
            id,
            added,
            user_id,
            path: path.into(),
            list,
            client,
            bus: bus.clone(),
            commands,
            open,
            calls,
            sync,
            tasks,
            notifier,
        })
    }

    /// Whether a restart now would interrupt something.
    pub async fn busy(&self) -> bool {
        if encryption::busy(&self.bus, &self.path).await {
            return true;
        }
        // What can't be sent now is kept, and goes once it can.
        self.state().await == state::CONNECTED && sending(&self.client).await
    }

    pub async fn in_call(&self) -> bool {
        !self.calls.lock().await.is_empty()
    }

    pub fn restart_sync(&self) {
        let _ = self.commands.try_send(Command::Restart);
    }

    pub fn try_now(&self) {
        let _ = self.commands.try_send(Command::TryNow);
    }

    pub async fn withdraw_notifications(&self) {
        self.notifier.withdraw_all().await;
    }

    /// Stops syncing and takes the account off the bus.
    pub async fn stop(mut self) -> Client {
        call::leave_all(&self.calls).await;
        let _ = self.commands.send(Command::Stop).await;
        if tokio::time::timeout(Duration::from_secs(10), &mut self.sync)
            .await
            .is_err()
        {
            tracing::warn!(user = self.user_id, "sync didn't stop in time");
            self.sync.abort();
        }
        self.tasks.shutdown().await;
        self.notifier.remember();
        notify::account_went();
        close_all(&self.bus, &self.open).await;
        let server = self.bus.object_server();
        let _ = server.remove::<AccountInterface, _>(&self.path).await;
        let _ = server.remove::<Encryption, _>(&self.path).await;
        let _ = server.remove::<Rooms, _>(&self.path).await;
        self.client
    }

    pub async fn state(&self) -> &'static str {
        match self
            .bus
            .object_server()
            .interface::<_, AccountInterface>(&self.path)
            .await
        {
            Ok(interface) => interface.get().await.status.state,
            Err(_) => state::ERROR,
        }
    }
}

/// Whether something is on its way to the server. Not if it failed for good, or
/// waits for a better connection.
async fn sending(client: &Client) -> bool {
    let echoes = client.send_queue().local_echoes().await.unwrap_or_default();
    echoes.into_iter().any(|(room, echoes)| {
        client
            .get_room(&room)
            .is_some_and(|r| r.send_queue().is_enabled())
            && echoes.iter().any(|echo| match &echo.content {
                LocalEchoContent::Event { send_error, .. }
                | LocalEchoContent::Redaction { send_error, .. } => send_error.is_none(),
                // Goes with what it's about.
                LocalEchoContent::React { .. } => false,
            })
    })
}

/// The State and Error properties, which change together.
#[derive(Clone, Debug, PartialEq)]
struct Status {
    state: &'static str,
    error: String,
}

impl Status {
    fn new(state: &'static str, error: impl Into<String>) -> Self {
        Self {
            state,
            error: error.into(),
        }
    }

    /// The sync service says it is running as soon as it starts; only the
    /// room list knows whether the server has answered yet.
    fn of(sync: &SyncState, list: &ListState) -> Self {
        match (sync, list) {
            (SyncState::Offline, _) => Self::new(state::OFFLINE, "the server can't be reached"),
            (SyncState::Error(e), _) => Self::new(state::ERROR, plain(&e.to_string())),
            (
                SyncState::Running,
                ListState::SettingUp | ListState::Recovering | ListState::Running,
            ) => Self::new(state::CONNECTED, ""),
            _ => Self::new(state::CONNECTING, ""),
        }
    }
}

/// Runs the sync until told to stop, and reports how it goes.
async fn keep_syncing(
    service: SyncService,
    client: Client,
    shared: Shared,
    mut stored: StoredAccount,
    path: ObjectPath<'static>,
    mut commands: mpsc::Receiver<Command>,
) {
    let bus = shared.bus.clone();
    let mut session = client.subscribe_to_session_changes();
    let mut sync_states = service.state();
    let mut list_states = service.room_list_service().state();
    let mut retry = RETRY_MIN;
    let mut retry_at = None;
    let mut was_connected = false;
    let mut brake = Brake::default();
    let mut asked = true;
    let mut braking = false;
    let mut tried = Instant::now();
    // Since when it works.
    let mut works = None;
    service.start().await;
    loop {
        let sync_state = sync_states.get();
        let mut status = Status::of(&sync_state, &list_states.get());
        if braking {
            status = Status::new(state::OFFLINE, "syncing keeps failing");
        }
        let connected = status.state == state::CONNECTED;
        if connected {
            retry = RETRY_MIN;
        }
        if connected && !was_connected {
            // What couldn't be sent meanwhile goes now.
            client.send_queue().set_enabled(true).await;
            client.send_queue().enable_upload_progress(true);
        }
        was_connected = connected;
        works = connected.then(|| works.unwrap_or_else(Instant::now));
        if matches!(sync_state, SyncState::Error(_) | SyncState::Terminated) {
            if retry_at.is_none() {
                tracing::warn!(account = %path, ?retry, "sync stopped: {}", status.error);
                retry_at = Some(tokio::time::Instant::now() + retry);
                retry = (retry * 2).min(RETRY_MAX);
            }
        } else if !braking {
            retry_at = None;
        }
        announce(&bus, &path, status).await;

        let wait = retry_at.unwrap_or_else(tokio::time::Instant::now);
        let steady = works.unwrap_or_else(Instant::now) + OFTEN_IN;
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Restart | Command::TryNow) if braking => {
                    // Phones wake often, and move between networks: that
                    // mustn't get around the brake.
                    if tried.elapsed() >= SOONEST {
                        retry_at = Some(tokio::time::Instant::now());
                    }
                }
                Some(Command::TryNow) => {}
                Some(Command::Restart) => {
                    stop_service(&service).await;
                    asked = true;
                    service.start().await;
                }
                Some(Command::Stop) | None => {
                    stop_service(&service).await;
                    // Renewed a moment ago, maybe. The old ones may not be
                    // used again: the server would end the session.
                    keep_session(&shared, &client, &mut stored).await;
                    return;
                }
            },
            Some(now) = sync_states.next() => {
                if matches!(now, SyncState::Running) && !std::mem::take(&mut asked) {
                    works = None;
                    if let Some(wait) = brake.started(Instant::now()) {
                        tracing::warn!(account = %path, ?wait, "syncing keeps failing");
                        stop_service(&service).await;
                        retry_at = Some(tokio::time::Instant::now() + wait);
                        braking = true;
                    }
                }
            }
            _ = list_states.next() => {}
            () = tokio::time::sleep_until(wait), if retry_at.is_some() => {
                retry_at = None;
                tried = Instant::now();
                asked |= std::mem::take(&mut braking);
                service.start().await;
            }
            () = tokio::time::sleep_until(steady.into()), if brake.waits > 0 && works.is_some() => {
                brake = Brake::default();
            }
            change = session.recv() => match change {
                Ok(SessionChange::UnknownToken(_)) => {
                    tracing::warn!(account = %path, "the server ended the session");
                    stop_service(&service).await;
                    let status = Status::new(state::SIGNED_OUT, "the server ended the session");
                    announce(&bus, &path, status).await;
                    // Nothing more to do but wait to be removed.
                    while let Some(Command::Restart | Command::TryNow) = commands.recv().await {}
                    return;
                }
                // The old tokens stop working soon: keep the new ones.
                Ok(SessionChange::TokensRefreshed) | Err(RecvError::Lagged(_)) => {
                    keep_session(&shared, &client, &mut stored).await;
                }
                // The client is gone, and the account with it.
                Err(RecvError::Closed) => return,
            },
        }
    }
}

/// Saves the account's current tokens.
async fn keep_session(shared: &Shared, client: &Client, stored: &mut StoredAccount) {
    if let Some(session) = Session::of(client) {
        stored.session = session;
        if let Err(e) = shared.secrets.save(stored).await {
            tracing::error!("could not save the new session: {e:#}");
        }
    }
}

/// Asked to stop before its first request is under way, the service misses it
/// and waits for ever. Dropping it ends its tasks all the same.
async fn stop_service(service: &SyncService) {
    if tokio::time::timeout(Duration::from_secs(2), service.stop())
        .await
        .is_err()
    {
        tracing::debug!("the sync service didn't stop in time; dropping it");
    }
}

/// Changes the State and Error properties if they are different.
async fn announce(bus: &zbus::Connection, path: &ObjectPath<'_>, status: Status) {
    let Ok(interface) = bus
        .object_server()
        .interface::<_, AccountInterface>(path)
        .await
    else {
        return;
    };
    let emitter = interface.signal_emitter();
    let mut account = interface.get_mut().await;
    if account.status == status {
        return;
    }
    tracing::info!(account = %path, state = status.state, "{}", status.error);
    account.status = status;
    // The error first: whoever waits for the state finds the reason in place.
    let _ = account.error_changed(emitter).await;
    let _ = account.state_changed(emitter).await;
}

pub struct AccountInterface {
    client: Client,
    user_id: String,
    device_id: String,
    homeserver: String,
    status: Status,
    settings: Arc<Settings>,
}

/// Tells when the account is signed in somewhere new.
async fn watch_sessions(client: Client, bus: zbus::Connection, user: String, new: bool) {
    let Some(me) = client.user_id().map(ToOwned::to_owned) else {
        return;
    };
    let Ok(changes) = client.encryption().devices_stream().await else {
        return;
    };
    let mut known = HashSet::new();
    // What a new account finds first isn't news.
    if let Ok(devices) = client.encryption().get_user_devices(&me).await {
        known.extend(devices.devices().map(|d| d.device_id().to_owned()));
    }
    let mut first = new;
    futures_util::pin_mut!(changes);
    while let Some(change) = changes.next().await {
        let Some(devices) = change.new.get(&me) else {
            continue;
        };
        for (id, device) in devices {
            if known.insert(id.clone()) && !first && Some(&**id) != client.device_id() {
                let name = device.display_name().unwrap_or(id.as_str());
                notify::new_session(&bus, &user, id.as_str(), name).await;
            }
        }
        first = false;
    }
}

#[zbus::interface(name = "net.dunevent.Spoon.Account")]
impl AccountInterface {
    #[zbus(property(emits_changed_signal = "const"))]
    fn user_id(&self) -> &str {
        &self.user_id
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn device_id(&self) -> &str {
        &self.device_id
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn homeserver(&self) -> &str {
        &self.homeserver
    }

    /// One of the values in `spoon_dbus::state`.
    #[zbus(property)]
    fn state(&self) -> &str {
        self.status.state
    }

    /// Why the account isn't connected, or "".
    #[zbus(property)]
    fn error(&self) -> &str {
        &self.status.error
    }

    async fn get_mark(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<(String, String, bool)> {
        let _working = access::check(&header)?;
        let mark = self.settings.mark(&self.user_id);
        Ok((mark.color, mark.icon, !mark.unlisted))
    }

    async fn get_verified_only(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        Ok(self.settings.verified_only(&self.user_id))
    }

    async fn set_color(
        &self,
        #[zbus(header)] header: Header<'_>,
        color: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if marks::parts(color).is_none() {
            return Err(zbus::fdo::Error::InvalidArgs(color.to_owned()));
        }
        let color = color.to_lowercase();
        match self.settings.set_mark(&self.user_id, |m| m.color = color) {
            true => Ok(()),
            false => Err(failed(gettext(
                "Another account has this color, or one that looks almost the same",
            ))),
        }
    }

    async fn set_icon(
        &self,
        #[zbus(header)] header: Header<'_>,
        icon: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if !marks::ICONS.contains(&icon) {
            return Err(zbus::fdo::Error::InvalidArgs(icon.to_owned()));
        }
        let icon = icon.to_owned();
        match self.settings.set_mark(&self.user_id, |m| m.icon = icon) {
            true => Ok(()),
            false => Err(failed(gettext("Another account has this icon"))),
        }
    }

    async fn set_listed(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.settings.set_mark(&self.user_id, |m| m.unlisted = !on);
        Ok(())
    }

    /// The user's own name and picture (`mxc://` URI), "" for none.
    async fn get_profile(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<(String, String)> {
        let _working = access::check(&header)?;
        let account = self.client.account();
        let name = account.get_display_name().await.map_err(failed)?;
        let avatar = account.get_avatar_url().await.map_err(failed)?;
        Ok((
            name.unwrap_or_default(),
            avatar.map(|u| u.to_string()).unwrap_or_default(),
        ))
    }

    async fn set_display_name(
        &self,
        #[zbus(header)] header: Header<'_>,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let name = Some(name.trim()).filter(|n| !n.is_empty());
        self.client
            .account()
            .set_display_name(name)
            .await
            .map_err(failed)
    }

    async fn set_picture(
        &self,
        #[zbus(header)] header: Header<'_>,
        path: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let account = self.client.account();
        if path.is_empty() {
            return account.set_avatar_url(None).await.map_err(failed);
        }
        let (mime, bytes) = media::picture_file(path).await.map_err(failed)?;
        account.upload_avatar(&mime, bytes).await.map_err(failed)?;
        Ok(())
    }

    async fn get_notify(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<bool> {
        let _working = access::check(&header)?;
        let settings = self.client.notification_settings().await;
        // The rule that says never, when it's on.
        let never = settings
            .is_push_rule_enabled(RuleKind::Override, PredefinedOverrideRuleId::Master)
            .await;
        Ok(!never.map_err(failed)?)
    }

    async fn set_notify(
        &self,
        #[zbus(header)] header: Header<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let settings = self.client.notification_settings().await;
        settings
            .set_push_rule_enabled(RuleKind::Override, PredefinedOverrideRuleId::Master, !on)
            .await
            .map_err(failed)
    }

    async fn get_notify_level(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<&'static str> {
        let _working = access::check(&header)?;
        let settings = self.client.notification_settings().await;
        let all = async |one| {
            let mode = settings
                .get_default_room_notification_mode(IsEncrypted::Yes, one)
                .await;
            mode == RoomNotificationMode::AllMessages
        };
        Ok(if all(IsOneToOne::No).await {
            "all"
        } else if all(IsOneToOne::Yes).await {
            "direct"
        } else {
            "mentions"
        })
    }

    async fn set_notify_level(
        &self,
        #[zbus(header)] header: Header<'_>,
        level: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let (direct, rooms) = match level {
            "all" => (true, true),
            "direct" => (true, false),
            "mentions" => (false, false),
            _ => {
                return Err(zbus::fdo::Error::InvalidArgs(format!("no level {level}")));
            }
        };
        let settings = self.client.notification_settings().await;
        for (one, all) in [(IsOneToOne::Yes, direct), (IsOneToOne::No, rooms)] {
            for encrypted in [IsEncrypted::Yes, IsEncrypted::No] {
                let mode = if all {
                    RoomNotificationMode::AllMessages
                } else {
                    RoomNotificationMode::MentionsAndKeywordsOnly
                };
                settings
                    .set_default_room_notification_mode(encrypted, one, mode)
                    .await
                    .map_err(failed)?;
            }
        }
        Ok(())
    }

    async fn get_account_page(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let Ok(server) = self.client.oauth().server_metadata().await else {
            return Ok(String::new());
        };
        let page = server.account_management_uri;
        Ok(page.map(|u| u.to_string()).unwrap_or_default())
    }

    async fn list_keywords(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<String>> {
        let _working = access::check(&header)?;
        let settings = self.client.notification_settings().await;
        Ok(settings.enabled_keywords().await.into_iter().collect())
    }

    async fn set_keyword(
        &self,
        #[zbus(header)] header: Header<'_>,
        word: &str,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let word = word.trim();
        if word.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs("no word".into()));
        }
        let settings = self.client.notification_settings().await;
        if on {
            settings.add_keyword(word.to_owned()).await.map_err(failed)
        } else {
            settings.remove_keyword(word).await.map_err(failed)
        }
    }

    async fn list_sessions(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<Dict>> {
        let _working = access::check(&header)?;
        let sessions = self.client.devices().await.map_err(failed)?.devices;
        let known = match self.client.user_id() {
            Some(me) => self.client.encryption().get_user_devices(me).await.ok(),
            None => None,
        };
        let mut sessions: Vec<_> = sessions
            .into_iter()
            .map(|s| {
                let current = s.device_id.as_str() == self.device_id;
                let seen = s.last_seen_ts.map_or(0, |t| u64::from(t.0));
                let device = known.as_ref().and_then(|k| k.get(&s.device_id));
                let verified = device.is_some_and(|d| d.is_verified_with_cross_signing());
                let mut dict = Dict::new();
                put(&mut dict, "id", s.device_id.as_str());
                put(&mut dict, "name", s.display_name.unwrap_or_default());
                put(&mut dict, "address", s.last_seen_ip.unwrap_or_default());
                put(&mut dict, "seen", seen);
                put(&mut dict, "current", current);
                put(&mut dict, "verified", verified);
                ((!current, std::cmp::Reverse(seen)), dict)
            })
            .collect();
        sessions.sort_by_key(|(order, _)| *order);
        Ok(sessions.into_iter().map(|(_, dict)| dict).collect())
    }

    async fn rename_session(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.client
            .rename_device(id.into(), name.trim())
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn get_session_page(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        // Those who sign in with a password don't have one.
        let Ok(server) = self.client.oauth().server_metadata().await else {
            return Ok(String::new());
        };
        let action = AccountManagementActionData::DeviceDelete(DeviceDeleteData::new(id.into()));
        let page = server.account_management_url_with_action(action);
        Ok(page.map(|u| u.to_string()).unwrap_or_default())
    }

    async fn end_session(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
        password: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let ids = [id.into()];
        // The first answer says what it takes.
        let session = match self.client.delete_devices(&ids, None).await {
            Ok(_) => return Ok(()),
            Err(e) => match e.as_uiaa_response() {
                Some(info) => info.session.clone(),
                None => return Err(failed(e)),
            },
        };
        let who = UserIdentifier::Matrix(MatrixUserIdentifier::new(self.user_id.clone()));
        let mut auth = Password::new(who, password.to_owned());
        auth.session = session;
        self.client
            .delete_devices(&ids, Some(AuthData::Password(auth)))
            .await
            .map_err(|e| match e.as_uiaa_response() {
                Some(_) => failed(gettext("That’s not the password")),
                None => failed(e),
            })?;
        Ok(())
    }

    /// What a link leads to, as the server found out.
    async fn get_link_preview(
        &self,
        #[zbus(header)] header: Header<'_>,
        url: &str,
    ) -> zbus::fdo::Result<Dict> {
        let _working = access::check(&header)?;
        let request = get_media_preview::v1::Request::new(url.to_owned());
        let answer = self.client.send(request).await.map_err(failed)?;
        let data: HashMap<String, serde_json::Value> = match answer.data {
            Some(data) => serde_json::from_str(data.get()).unwrap_or_default(),
            None => HashMap::new(),
        };
        let mut dict = Dict::new();
        for (key, name) in [
            ("og:title", "title"),
            ("og:description", "description"),
            ("og:site_name", "site"),
            ("og:image", "picture"),
        ] {
            let text = data.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            // Some pages put a whole article there.
            let text: String = text.trim().chars().take(400).collect();
            if key == "og:image" && !text.starts_with("mxc://") {
                put(&mut dict, name, "");
            } else {
                put(&mut dict, name, text);
            }
        }
        Ok(dict)
    }

    /// A small version of a picture, from its `mxc://` URI.
    async fn get_avatar(
        &self,
        #[zbus(header)] header: Header<'_>,
        uri: &str,
    ) -> zbus::fdo::Result<OwnedFd> {
        let _working = access::check(&header)?;
        let bytes = media::fetch_scaled(&self.client, uri.into(), 128, 128)
            .await
            .and_then(|bytes| media::memory_file(&bytes));
        bytes.map_err(failed)
    }

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> u32 {
        ACCOUNT_API_VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer() {
        let (mut brake, start) = (Brake::default(), Instant::now());
        let mut after = |minutes: u64| {
            let wait = brake.started(start + Duration::from_secs(minutes * 60));
            wait.map(|w| w.as_secs() / 60)
        };
        // Now and then is fine.
        for i in 0..20 {
            assert_eq!(after(i * 2), None);
        }
        // Too often.
        let waits: Vec<_> = (0..14).filter_map(|_| after(40)).collect();
        assert_eq!(waits, [1, 1, 2, 3, 5, 8, 13, 21, 21, 21]);
        // Trying less often isn't working.
        assert_eq!(after(500), Some(21));
    }
}
