//! `net.dunevent.Spoon.Daemon` on the root object.

use anyhow::Context as _;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use matrix_sdk::Client;
use matrix_sdk::ruma::UserId;
use spoon_dbus::{DAEMON_API_VERSION, ROOT_PATH};
use tokio::sync::{Mutex, watch};
use tokio::task::AbortHandle;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};

use crate::account::{Account, Shared};
use crate::i18n::{fill, gettext};
use crate::login::{BeginError, BrowserLogin};
use crate::problem::failed;
use crate::secrets::{StoredAccount, hex, random};
use crate::settings::{LinkPreviews, Settings};
use crate::{access, login, update};

/// How long an answer gets to reach the caller before the daemon ends.
const ANSWER_TIME: Duration = Duration::from_secs(1);

/// How long the user has to finish in the browser.
const BROWSER_TIME: Duration = Duration::from_secs(15 * 60);

/// Every account the daemon is running, oldest first.
pub struct Accounts {
    shared: Shared,
    running: Mutex<Vec<Account>>,
    /// Held while an account is being added, so that the same one can't be
    /// added twice at once.
    adding: Mutex<()>,
    /// Sign-ins waiting for the browser.
    logins: Mutex<HashMap<String, AbortHandle>>,
}

impl Accounts {
    pub fn new(shared: Shared) -> Arc<Self> {
        Arc::new(Self {
            shared,
            running: Mutex::default(),
            adding: Mutex::default(),
            logins: Mutex::default(),
        })
    }

    /// Starts every stored account.
    pub async fn load(&self) -> anyhow::Result<()> {
        for stored in self.shared.secrets.load().await? {
            let user = stored.session.meta().user_id.clone();
            let started = async {
                let verified_only = self.shared.settings.verified_only(user.as_str());
                let client = login::restore(&stored, verified_only).await?;
                Account::start(&self.shared, client, stored, false).await
            };
            match started.await {
                Ok(account) => self.running.lock().await.push(account),
                Err(e) => tracing::error!(%user, "could not start the account: {e:#}"),
            }
        }
        Ok(())
    }

    /// Stops every account; they come back with the next start.
    pub async fn stop_all(&self) {
        let accounts = std::mem::take(&mut *self.running.lock().await);
        futures_util::future::join_all(accounts.into_iter().map(Account::stop)).await;
    }

    pub async fn restart_sync(&self) {
        for account in &*self.running.lock().await {
            account.restart_sync();
        }
    }

    /// For those where syncing kept failing.
    pub async fn try_now(&self) {
        for account in &*self.running.lock().await {
            account.try_now();
        }
    }

    /// Whether a restart now would interrupt a sign-in, a verification or
    /// something being sent.
    pub async fn busy(&self) -> bool {
        if !self.logins.lock().await.is_empty() {
            return true;
        }
        for account in &*self.running.lock().await {
            if account.busy().await {
                return true;
            }
        }
        false
    }

    /// Every account's state, and how many messages are unread in all.
    pub async fn status(&self) -> (Vec<&'static str>, u64) {
        let running = self.running.lock().await;
        let mut states = Vec::new();
        for account in &*running {
            states.push(account.state().await);
        }
        (states, running.iter().map(|a| a.list.unread()).sum())
    }

    async fn check_new(&self, user_id: &str) -> anyhow::Result<()> {
        let running = self.running.lock().await;
        if running.iter().any(|a| a.user_id == user_id) {
            anyhow::bail!(fill(
                &gettext("{user} is already added"),
                &[("user", user_id)]
            ));
        }
        Ok(())
    }

    /// Keeps and starts an account that has just signed in.
    async fn adopt(
        &self,
        client: Client,
        stored: StoredAccount,
    ) -> anyhow::Result<OwnedObjectPath> {
        let _adding = self.adding.lock().await;
        let id = stored.id.clone();
        let started = async {
            // The server has the last word on who signed in.
            self.check_new(stored.session.meta().user_id.as_str())
                .await?;
            // As it was signed in; not what was chosen before it was removed.
            let user = stored.session.meta().user_id.as_str();
            self.shared.settings.set_verified_only(user, true);
            self.shared.secrets.save(&stored).await?;
            Account::start(&self.shared, client.clone(), stored, true).await
        };
        match started.await {
            Ok(account) => {
                let path = account.path.clone();
                self.running.lock().await.push(account);
                Ok(path)
            }
            Err(e) => {
                self.forget(client, &id).await;
                Err(e)
            }
        }
    }

    /// Chooses who can read what an account sends. That's settled when its data
    /// is opened, so it's closed and opened again, at the same path.
    async fn set_verified_only(&self, path: &ObjectPath<'_>, on: bool) -> anyhow::Result<()> {
        // Held to the end: nobody is to find it missing.
        let mut running = self.running.lock().await;
        let index = running.iter().position(|a| a.path.as_ref() == *path);
        let index = index.context("no such account")?;
        let settings = &self.shared.settings;
        let user = running[index].user_id.clone();
        if settings.verified_only(&user) == on {
            return Ok(());
        }
        if running[index].in_call().await {
            anyhow::bail!(gettext("This can’t be changed during a call"));
        }
        settings.set_verified_only(&user, on);
        let account = running.remove(index);
        let id = account.id.clone();
        close(account.stop().await).await;
        // Only now: its sign-in may have been renewed until then.
        let stored = self.shared.secrets.load().await?;
        let stored = stored.into_iter().find(|s| s.id == id);
        let stored = stored.context("the account is gone")?;
        let client = login::restore(&stored, on).await?;
        let account = Account::start(&self.shared, client, stored, false).await?;
        running.insert(index, account);
        Ok(())
    }

    /// Signs out and deletes everything kept locally.
    async fn forget(&self, client: Client, id: &str) {
        // Right after signing in, encryption is still being set up. A server
        // that gets keys during the sign-out may list the device again.
        let encryption = client.encryption();
        let set_up = encryption.wait_for_e2ee_initialization_tasks();
        let _ = tokio::time::timeout(Duration::from_secs(5), set_up).await;
        match tokio::time::timeout(Duration::from_secs(15), client.logout()).await {
            Ok(Ok(())) => {}
            // Offline, say. The local data goes all the same, as asked.
            Ok(Err(e)) => tracing::warn!("could not sign out on the server: {e}"),
            Err(_) => tracing::warn!("the server didn't answer the sign-out"),
        }
        drop(client);
        if let Err(e) = self.shared.secrets.delete(id).await {
            tracing::warn!("could not delete the account's secret: {e:#}");
        }
        if let Err(e) = std::fs::remove_dir_all(login::account_dir(id)) {
            tracing::warn!("could not delete the account's data: {e}");
        }
    }

    /// Waits for the browser, then tells the window how it went.
    async fn finish_login(self: Arc<Self>, id: String, login: BrowserLogin) {
        let finished = tokio::time::timeout(BROWSER_TIME, login.finish())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!(gettext("The sign-in took too long"))));
        // From here on it can't be cancelled halfway.
        self.logins.lock().await.remove(&id);
        let this = self.clone();
        tokio::spawn(async move {
            let result = match finished {
                Ok((client, stored)) => this.adopt(client, stored).await,
                Err(e) => Err(e),
            };
            let (path, error) = match result {
                Ok(path) => (path, String::new()),
                Err(e) => (OwnedObjectPath::default(), format!("{e:#}")),
            };
            if let Ok(emitter) = SignalEmitter::new(&this.shared.bus, ROOT_PATH) {
                let _ = Daemon::login_finished(&emitter, id, path, error).await;
            }
        });
    }
}

/// Waits until nothing uses an account's data any more: two at once would
/// corrupt its encryption sessions.
async fn close(client: Client) {
    client.send_queue().set_enabled(false).await;
    // Let go of with the last of the client.
    let used = Arc::new(());
    client.add_event_handler_context(used.clone());
    drop(client);
    for _ in 0..200 {
        if Arc::strong_count(&used) == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tracing::warn!("an account's data is still in use");
}

pub struct Daemon {
    pub accounts: Arc<Accounts>,
    pub settings: Arc<Settings>,
    pub quit: watch::Sender<bool>,
    /// Another daemon follows this one.
    pub followed: Arc<AtomicBool>,
    /// Whether a window is open.
    pub window: watch::Receiver<bool>,
}

#[zbus::interface(name = "net.dunevent.Spoon.Daemon")]
impl Daemon {
    /// Signs in with a password and starts syncing. Returns the account's path
    /// once the server has accepted the login.
    ///
    /// Options: `homeserver` (s), the server's URL, to skip discovery.
    async fn add_account(
        &self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
        password: &str,
        options: HashMap<&str, Value<'_>>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let _working = access::check(&header)?;
        let invalid = |e: String| zbus::fdo::Error::InvalidArgs(e);
        let user_id = UserId::parse(user_id.trim())
            .map_err(|_| invalid(gettext("Not a Matrix ID, like @user:example.org")))?;
        let mut homeserver = None;
        for (key, value) in &options {
            match (*key, value) {
                ("homeserver", Value::Str(url)) => homeserver = Some(url.as_str()),
                _ => return Err(invalid(format!("unknown or mistyped option: {key}"))),
            }
        }
        let added = async {
            self.accounts.check_new(user_id.as_str()).await?;
            let (client, stored) = login::with_password(&user_id, password, homeserver).await?;
            self.accounts.adopt(client, stored).await
        };
        added.await.map_err(failed)
    }

    /// Starts signing in with the browser. Returns an ID and the page to open.
    async fn begin_login(
        &self,
        #[zbus(header)] header: Header<'_>,
        server: &str,
    ) -> zbus::fdo::Result<(String, String)> {
        let _working = access::check(&header)?;
        let login = match BrowserLogin::begin(server).await {
            Ok(login) => login,
            Err(BeginError::PasswordOnly) => {
                return Err(zbus::fdo::Error::NotSupported(gettext(
                    "This server only takes passwords",
                )));
            }
            Err(BeginError::Other(e)) => return Err(failed(e)),
        };
        let id = hex(&random::<8>().map_err(failed)?);
        let url = login.url.clone();
        let mut logins = self.accounts.logins.lock().await;
        let task = tokio::spawn(self.accounts.clone().finish_login(id.clone(), login));
        logins.insert(id.clone(), task.abort_handle());
        Ok((id, url))
    }

    /// Gives up an attempt to sign in with the browser.
    async fn cancel_login(
        &self,
        #[zbus(header)] header: Header<'_>,
        id: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if let Some(task) = self.accounts.logins.lock().await.remove(id) {
            task.abort();
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn login_finished(
        emitter: &SignalEmitter<'_>,
        id: String,
        account: OwnedObjectPath,
        error: String,
    ) -> zbus::Result<()>;

    /// The room the window has in front of the user.
    async fn set_viewing(
        &self,
        #[zbus(header)] header: Header<'_>,
        account: ObjectPath<'_>,
        room: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.accounts
            .shared
            .activity
            .set_viewing(account.as_str(), room);
        Ok(())
    }

    /// Signs an account out and deletes all its local data.
    async fn remove_account(
        &self,
        #[zbus(header)] header: Header<'_>,
        account: ObjectPath<'_>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let account = {
            let mut running = self.accounts.running.lock().await;
            let index = running
                .iter()
                .position(|a| a.path.as_ref() == account)
                .ok_or_else(|| zbus::fdo::Error::UnknownObject(account.to_string()))?;
            running.remove(index)
        };
        let id = account.id.clone();
        self.settings.forget_mark(&account.user_id);
        account.withdraw_notifications().await;
        let client = account.stop().await;
        self.accounts.forget(client, &id).await;
        Ok(())
    }

    /// Whether only devices that their owners have verified can read what an
    /// account sends.
    async fn set_verified_only(
        &self,
        #[zbus(header)] header: Header<'_>,
        account: ObjectPath<'_>,
        on: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let set = self.accounts.set_verified_only(&account, on).await;
        set.map_err(failed)
    }

    /// Lists the accounts' object paths, oldest first.
    async fn list_accounts(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        let _working = access::check(&header)?;
        let running = self.accounts.running.lock().await;
        let mut accounts: Vec<_> = running.iter().collect();
        accounts.sort_by_key(|a| a.added);
        Ok(accounts.into_iter().map(|a| a.path.clone()).collect())
    }

    /// Stops syncing and exits.
    async fn quit(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let _ = self.quit.send(true);
        Ok(())
    }

    /// Makes way for another daemon, unless that would interrupt something.
    /// Returns whether it does. `window`: asked by a window that just opened.
    async fn step_aside(
        &self,
        #[zbus(header)] header: Header<'_>,
        window: bool,
    ) -> zbus::fdo::Result<bool> {
        drop(access::check(&header)?);
        // Twice: one thing often leads to another.
        for wait in [Duration::from_millis(500), Duration::ZERO] {
            if (*self.window.borrow() && !window) || update::busy(&self.accounts).await {
                return Ok(false);
            }
            tokio::time::sleep(wait).await;
        }
        // Told to quit for good meanwhile: then no other is to follow.
        if *self.quit.borrow() {
            return Ok(false);
        }
        tracing::info!("stepping aside for another daemon");
        // Not before the answer has arrived, or it looks like that as well.
        // Through Flatpak's proxies it takes a moment.
        let (quit, followed) = (self.quit.clone(), self.followed.clone());
        tokio::spawn(async move {
            tokio::time::sleep(ANSWER_TIME).await;
            followed.store(true, Ordering::Relaxed);
            quit.send_replace(true);
        });
        Ok(true)
    }

    #[zbus(property)]
    fn version(&self) -> String {
        spoon_dbus::version()
    }

    #[zbus(property)]
    fn run_in_background(&self) -> bool {
        self.settings.get().run_in_background
    }

    #[zbus(property)]
    fn set_run_in_background(&mut self, on: bool) {
        self.settings.change(|v| v.run_in_background = on);
    }

    #[zbus(property)]
    fn start_at_login(&self) -> bool {
        let values = self.settings.get();
        values.start_at_login && values.run_in_background
    }

    #[zbus(property)]
    fn set_start_at_login(&mut self, on: bool) {
        self.settings.change(|v| v.start_at_login = on);
    }

    #[zbus(property)]
    fn open_at_newest(&self) -> bool {
        self.settings.get().open_at_newest
    }

    #[zbus(property)]
    fn set_open_at_newest(&mut self, on: bool) {
        self.settings.change(|v| v.open_at_newest = on);
    }

    #[zbus(property)]
    fn send_typing(&self) -> bool {
        self.settings.get().send_typing
    }

    #[zbus(property)]
    fn set_send_typing(&mut self, on: bool) {
        self.settings.change(|v| v.send_typing = on);
    }

    #[zbus(property)]
    fn send_receipts(&self) -> bool {
        self.settings.get().send_receipts
    }

    #[zbus(property)]
    fn set_send_receipts(&mut self, on: bool) {
        self.settings.change(|v| v.send_receipts = on);
    }

    #[zbus(property)]
    fn markdown(&self) -> bool {
        self.settings.get().markdown
    }

    #[zbus(property)]
    fn set_markdown(&mut self, on: bool) {
        self.settings.change(|v| v.markdown = on);
    }

    #[zbus(property)]
    fn enter_new_line(&self) -> bool {
        self.settings.get().enter_new_line
    }

    #[zbus(property)]
    fn set_enter_new_line(&mut self, on: bool) {
        self.settings.change(|v| v.enter_new_line = on);
    }

    #[zbus(property)]
    fn compress_photos(&self) -> bool {
        self.settings.get().compress_photos
    }

    #[zbus(property)]
    fn set_compress_photos(&mut self, on: bool) {
        self.settings.change(|v| v.compress_photos = on);
    }

    #[zbus(property)]
    fn clean_photos(&self) -> bool {
        self.settings.get().clean_photos
    }

    #[zbus(property)]
    fn set_clean_photos(&mut self, on: bool) {
        self.settings.change(|v| v.clean_photos = on);
    }

    #[zbus(property)]
    fn hide_images(&self) -> bool {
        self.settings.get().hide_images
    }

    #[zbus(property)]
    fn set_hide_images(&mut self, on: bool) {
        self.settings.change(|v| v.hide_images = on);
    }

    #[zbus(property)]
    fn warn_on_quit(&self) -> bool {
        self.settings.get().warn_on_quit
    }

    #[zbus(property)]
    fn set_warn_on_quit(&mut self, on: bool) {
        self.settings.change(|v| v.warn_on_quit = on);
    }

    #[zbus(property)]
    fn hide_content(&self) -> bool {
        self.settings.get().hide_content
    }

    #[zbus(property)]
    fn set_hide_content(&mut self, on: bool) {
        self.settings.change(|v| v.hide_content = on);
    }

    #[zbus(property)]
    fn mark_style(&self) -> &str {
        match self.settings.get().badges {
            true => "badge",
            false => "ring",
        }
    }

    #[zbus(property)]
    fn set_mark_style(&mut self, style: &str) {
        self.settings.change(|v| v.badges = style == "badge");
    }

    #[zbus(property)]
    fn link_previews(&self) -> &str {
        match self.settings.get().link_previews {
            LinkPreviews::Never => "never",
            LinkPreviews::Unencrypted => "unencrypted",
            LinkPreviews::Always => "always",
        }
    }

    #[zbus(property)]
    fn set_link_previews(&mut self, when: &str) -> zbus::Result<()> {
        let when = match when {
            "never" => LinkPreviews::Never,
            "unencrypted" => LinkPreviews::Unencrypted,
            "always" => LinkPreviews::Always,
            _ => return Err(zbus::fdo::Error::InvalidArgs(when.to_owned()).into()),
        };
        self.settings.change(|v| v.link_previews = when);
        Ok(())
    }

    #[zbus(property)]
    fn hide_images_in_public(&self) -> bool {
        self.settings.get().hide_images_in_public
    }

    #[zbus(property)]
    fn set_hide_images_in_public(&mut self, on: bool) {
        self.settings.change(|v| v.hide_images_in_public = on);
    }

    #[zbus(property)]
    fn hide_invite_pictures(&self) -> bool {
        self.settings.get().hide_invite_pictures
    }

    #[zbus(property)]
    fn set_hide_invite_pictures(&mut self, on: bool) {
        self.settings.change(|v| v.hide_invite_pictures = on);
    }

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> u32 {
        DAEMON_API_VERSION
    }
}
