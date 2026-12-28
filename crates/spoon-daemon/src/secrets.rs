//! What must stay secret, one item per account in the user's keyring: the
//! Matrix session and the key that encrypts the account's local database.

use std::path::PathBuf;

use crate::i18n::gettext;
use anyhow::Context;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::authentication::oauth::OAuthSession;
use matrix_sdk::{AuthSession, Client, SessionMeta};
use serde::{Deserialize, Serialize};

/// Which of the two forms of sliding sync the server speaks. Remembered so
/// that starting without a network doesn't need to ask it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlidingSync {
    Stable,
    Unstable,
}

/// A session, by how it was signed in.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Session {
    /// With a password or a single sign-on page.
    Matrix(MatrixSession),
    /// With the browser, through OAuth.
    OAuth(OAuthSession),
}

impl Session {
    pub fn of(client: &Client) -> Option<Self> {
        if let Some(session) = client.oauth().full_session() {
            return Some(Self::OAuth(session));
        }
        client.matrix_auth().session().map(Self::Matrix)
    }

    pub fn meta(&self) -> &SessionMeta {
        match self {
            Self::Matrix(session) => &session.meta,
            Self::OAuth(session) => &session.user.meta,
        }
    }
}

impl From<Session> for AuthSession {
    fn from(session: Session) -> Self {
        match session {
            Session::Matrix(session) => session.into(),
            Session::OAuth(session) => session.into(),
        }
    }
}

/// Everything needed to bring an account back after a restart.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredAccount {
    /// Names the object path and the data directory.
    pub id: String,
    /// Seconds since 1970, for listing the oldest first.
    pub added: u64,
    pub homeserver: String,
    pub sliding_sync: SlidingSync,
    /// Encrypts the local database.
    pub store_key: [u8; 32],
    pub session: Session,
}

pub enum Secrets {
    Keyring(oo7::Keyring),
    /// Plain files, for the tests only.
    Files(PathBuf),
}

impl Secrets {
    pub async fn open() -> anyhow::Result<Self> {
        if let Some(dir) = std::env::var_os("SPOON_TEST_PLAINTEXT_SECRETS_DIR") {
            tracing::warn!("keeping secrets in plain files: only for tests");
            return Ok(Self::Files(dir.into()));
        }
        let keyring = oo7::Keyring::new().await.context(gettext(
            "The keyring, where sign-ins are kept, can’t be opened",
        ))?;
        keyring.unlock().await.context(gettext(
            "The keyring, where sign-ins are kept, wasn’t unlocked",
        ))?;
        Ok(Self::Keyring(keyring))
    }

    /// Every account, oldest first.
    pub async fn load(&self) -> anyhow::Result<Vec<StoredAccount>> {
        let mut raw: Vec<Vec<u8>> = Vec::new();
        match self {
            Self::Keyring(keyring) => {
                let attributes = [("application", spoon_dbus::APP_ID), ("purpose", "account")];
                for item in keyring.search_items(&attributes).await? {
                    raw.push(item.secret().await?.to_vec());
                }
            }
            Self::Files(dir) => {
                for entry in std::fs::read_dir(dir)? {
                    raw.push(std::fs::read(entry?.path())?);
                }
            }
        }
        let mut accounts = Vec::new();
        for bytes in raw {
            // One unreadable item shouldn't take the other accounts down.
            match serde_json::from_slice::<StoredAccount>(&bytes) {
                Ok(account) => accounts.push(account),
                // Not the error itself: it can quote the secret.
                Err(_) => tracing::error!("an account in the keyring is unreadable; skipping it"),
            }
        }
        accounts.sort_by(|a, b| (a.added, &a.id).cmp(&(b.added, &b.id)));
        Ok(accounts)
    }

    pub async fn save(&self, account: &StoredAccount) -> anyhow::Result<()> {
        let secret = serde_json::to_vec(account)?;
        match self {
            Self::Keyring(keyring) => {
                let label = format!("Spoon: {}", account.session.meta().user_id);
                keyring
                    .create_item(&label, &attributes(&account.id), secret, true)
                    .await?;
            }
            Self::Files(dir) => std::fs::write(dir.join(&account.id), secret)?,
        }
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> anyhow::Result<()> {
        match self {
            Self::Keyring(keyring) => keyring.delete(&attributes(id)).await?,
            Self::Files(dir) => std::fs::remove_file(dir.join(id))?,
        }
        Ok(())
    }
}

fn attributes(id: &str) -> [(&'static str, &str); 3] {
    [
        ("application", spoon_dbus::APP_ID),
        ("purpose", "account"),
        ("account", id),
    ]
}

pub fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
