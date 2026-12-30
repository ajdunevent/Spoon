//! Building a Matrix client: for a new sign-in, or from a stored account.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use matrix_sdk::authentication::oauth::OAuthError;
use matrix_sdk::authentication::oauth::error::OAuthDiscoveryError;
use matrix_sdk::authentication::oauth::registration::{
    ApplicationType, ClientMetadata, Localized, OAuthGrantType,
};
use matrix_sdk::encryption::{BackupDownloadStrategy, EncryptionSettings};
use matrix_sdk::ruma::UserId;
use matrix_sdk::ruma::api::client::session::get_login_types::v3::LoginType;
use matrix_sdk::ruma::api::error::ErrorKind;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::sliding_sync::{Version, VersionBuilder};
use matrix_sdk::utils::UrlOrQuery;
use matrix_sdk::utils::local_server::{
    LocalServerBuilder, LocalServerRedirectHandle, LocalServerResponse,
};
use matrix_sdk::{Client, ClientBuilder, SqliteStoreConfig};
use matrix_sdk_base::crypto::CollectStrategy;
use url::Url;

use crate::i18n::gettext;
use crate::secrets::{Session, SlidingSync, StoredAccount, hex, random};

/// `$SPOON_DATA_DIR`, or `spoon` in the user's data directory.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SPOON_DATA_DIR") {
        return dir.into();
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        });
    base.join("spoon")
}

/// Where an account's encrypted database is.
pub fn account_dir(id: &str) -> PathBuf {
    data_dir().join("accounts").join(id)
}

/// `verified_only`: whether only devices that their owners have verified get the
/// keys to what's sent, as Matrix recommends (MSC4153).
fn builder(dir: &Path, store_key: &[u8; 32], verified_only: bool) -> ClientBuilder {
    // A random key rather than a passphrase, which would go through a slow
    // derivation, four times over, at every start.
    let store = SqliteStoreConfig::with_low_memory_config(dir).key(Some(store_key));
    Client::builder()
        .sqlite_store_with_config_and_cache_path(store, None::<&Path>)
        .user_agent(concat!("Spoon/", env!("CARGO_PKG_VERSION")))
        // New tokens reach the keyring from the account's sync loop.
        .handle_refresh_tokens()
        .with_encryption_settings(EncryptionSettings {
            // Only for accounts that have none yet.
            auto_enable_cross_signing: true,
            auto_enable_backups: true,
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
        })
        .with_room_key_recipient_strategy(if verified_only {
            CollectStrategy::IdentityBasedStrategy
        } else {
            CollectStrategy::AllDevices
        })
}

/// A place for a new account's data, deleted again unless the sign-in works.
pub struct NewAccount {
    pub id: String,
    dir: PathBuf,
    store_key: [u8; 32],
    keep: bool,
}

impl Drop for NewAccount {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl NewAccount {
    fn create() -> anyhow::Result<Self> {
        let id = hex(&random::<8>()?);
        let dir = account_dir(&id);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self {
            id,
            dir,
            store_key: random()?,
            keep: false,
        })
    }

    /// `server`: a server name, a URL or a Matrix ID.
    async fn client(&self, server: &str) -> anyhow::Result<Client> {
        let builder = builder(&self.dir, &self.store_key, true);
        let builder = match UserId::parse(server) {
            Ok(user) => builder.server_name(user.server_name()),
            Err(_) => builder.server_name_or_homeserver_url(server),
        };
        let client = builder
            .sliding_sync_version_builder(VersionBuilder::Discover)
            .build()
            .await
            .map_err(|e| {
                tracing::info!("could not use this server: {e}");
                anyhow::anyhow!(gettext(
                    "There is no Matrix server here, or it can’t be reached"
                ))
            })?;
        Ok(client)
    }

    /// Once signed in: what to put in the keyring.
    fn finish(mut self, client: &Client) -> anyhow::Result<StoredAccount> {
        let stored = StoredAccount {
            id: self.id.clone(),
            added: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            homeserver: client.homeserver().to_string(),
            sliding_sync: match client.sliding_sync_version() {
                Version::Stable => SlidingSync::Stable,
                Version::Unstable => SlidingSync::Unstable,
                Version::None => {
                    anyhow::bail!(gettext("This server is too old for Spoon"))
                }
            },
            store_key: self.store_key,
            session: Session::of(client).context("signed in, but there is no session")?,
        };
        self.keep = true;
        Ok(stored)
    }
}

/// Signs in with a password. Nothing is left on disk if it fails.
pub async fn with_password(
    user_id: &UserId,
    password: &str,
    homeserver: Option<&str>,
) -> anyhow::Result<(Client, StoredAccount)> {
    let new = NewAccount::create()?;
    let client = new.client(homeserver.unwrap_or(user_id.as_str())).await?;
    client
        .matrix_auth()
        .login_username(user_id, password)
        .initial_device_display_name("Spoon")
        .request_refresh_token()
        .send()
        .await
        .map_err(|e| match e.client_api_error_kind() {
            Some(ErrorKind::Forbidden) => anyhow::anyhow!(gettext("Wrong username or password")),
            _ => e.into(),
        })?;
    let stored = new.finish(&client)?;
    Ok((client, stored))
}

/// Why signing in with the browser couldn't start.
pub enum BeginError {
    /// The server takes nothing but passwords.
    PasswordOnly,
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for BeginError {
    fn from(e: E) -> Self {
        Self::Other(e.into())
    }
}

/// A sign-in waiting for the user to finish in the browser.
pub struct BrowserLogin {
    new: NewAccount,
    client: Client,
    redirect: LocalServerRedirectHandle,
    oauth: bool,
    /// The page to open.
    pub url: String,
}

impl BrowserLogin {
    pub async fn begin(server: &str) -> Result<Self, BeginError> {
        let new = NewAccount::create()?;
        let client = new.client(server.trim()).await?;
        let page = format!(
            "<!DOCTYPE html><meta charset=utf-8><title>Spoon</title>\
             <body style=\"font:1.2em sans-serif;text-align:center;margin:20vh 1em\">\
             <h1>{}</h1><p>{}",
            gettext("Almost there"),
            gettext("You can close this page and go back to Spoon."),
        );
        let (redirect_uri, redirect) = LocalServerBuilder::new()
            .response(LocalServerResponse::Html(page))
            .spawn()
            .await?;

        let oauth = match client.oauth().server_metadata().await {
            Ok(_) => true,
            Err(OAuthDiscoveryError::NotSupported) => false,
            Err(e) => return Err(e.into()),
        };
        let url = if oauth {
            let mut login = client.oauth().login(
                redirect_uri.clone(),
                None,
                Some(metadata(&redirect_uri)?.into()),
                None,
            );
            if let Ok(user) = UserId::parse(server) {
                login = login.user_id_hint(&user);
            }
            login.build().await?.url.to_string()
        } else {
            let types = client.matrix_auth().get_login_types().await?;
            if !types.flows.iter().any(|t| matches!(t, LoginType::Sso(_))) {
                return Err(BeginError::PasswordOnly);
            }
            client
                .matrix_auth()
                .get_sso_login_url(redirect_uri.as_str(), None)
                .await?
        };
        Ok(Self {
            new,
            client,
            redirect,
            oauth,
            url,
        })
    }

    /// Waits for the browser to come back, and signs in.
    pub async fn finish(self) -> anyhow::Result<(Client, StoredAccount)> {
        let query = self
            .redirect
            .await
            .context("the browser came back without an answer")?;
        let answer = UrlOrQuery::Query(query.0);
        if self.oauth {
            match self.client.oauth().finish_login(answer).await {
                Ok(()) => {}
                Err(matrix_sdk::Error::OAuth(e))
                    if matches!(*e, OAuthError::AuthorizationCode(ref e)
                        if e.to_string().contains("access_denied")) =>
                {
                    anyhow::bail!(gettext("The sign-in was cancelled"));
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            self.client
                .matrix_auth()
                .login_with_sso_callback(answer)?
                .initial_device_display_name("Spoon")
                .request_refresh_token()
                .send()
                .await?;
        }
        let stored = self.new.finish(&self.client)?;
        Ok((self.client, stored))
    }
}

/// How Spoon introduces itself to a server that doesn't know it.
fn metadata(redirect_uri: &Url) -> anyhow::Result<Raw<ClientMetadata>> {
    // Any port is fine for a server on this computer, so none is given.
    let mut uri = redirect_uri.clone();
    let _ = uri.set_port(None);
    let mut metadata = ClientMetadata::new(
        ApplicationType::Native,
        vec![OAuthGrantType::AuthorizationCode {
            redirect_uris: vec![uri],
        }],
        Localized::new(Url::parse("https://dunevent.net/")?, []),
    );
    metadata.client_name = Some(Localized::new("Spoon".to_owned(), []));
    Ok(Raw::new(&metadata)?)
}

/// Brings a stored account back. Works without a network.
pub async fn restore(account: &StoredAccount, verified_only: bool) -> anyhow::Result<Client> {
    let client = builder(&account_dir(&account.id), &account.store_key, verified_only)
        .homeserver_url(&account.homeserver)
        .sliding_sync_version_builder(match account.sliding_sync {
            SlidingSync::Stable => VersionBuilder::Stable,
            SlidingSync::Unstable => VersionBuilder::Unstable,
        })
        .build()
        .await
        .context("could not open the account's data")?;
    client
        .restore_session(account.session.clone())
        .await
        .context("could not restore the session")?;
    Ok(client)
}
