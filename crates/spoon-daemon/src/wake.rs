//! Waking from suspend, and the status line in GNOME's Background Apps.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use spoon_dbus::state;
use zbus::zvariant::Value;

use crate::daemon::Accounts;
use crate::i18n::{fill, gettext, ngettext};

/// Connections that died while the computer slept take a while to be noticed:
/// on waking, every account starts its sync afresh. Inside Flatpak this needs
/// `--system-talk-name=org.freedesktop.login1`.
pub async fn watch(accounts: Arc<Accounts>) {
    let run = async {
        let system = zbus::Connection::system().await?;
        let logind = zbus::Proxy::new(
            &system,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let mut sleeps = logind.receive_signal("PrepareForSleep").await?;
        while let Some(signal) = sleeps.next().await {
            if let Ok(false) = signal.body().deserialize::<bool>() {
                tracing::info!("woke from suspend; syncing afresh");
                // The network needs a moment to come back.
                tokio::time::sleep(Duration::from_secs(3)).await;
                accounts.restart_sync().await;
            }
        }
        zbus::Result::Ok(())
    };
    if let Err(e) = run.await {
        tracing::debug!("not watching for waking from suspend: {e}");
    }
}

/// Tries again on another network, if syncing kept failing. Being offline is
/// something else, which the SDK sees to.
pub async fn watch_network(bus: zbus::Connection, accounts: Arc<Accounts>) {
    let run = async {
        let network = zbus::Proxy::new(
            &bus,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.NetworkMonitor",
        )
        .await?;
        let mut changes = network.receive_signal("changed").await?;
        while changes.next().await.is_some() {
            accounts.try_now().await;
        }
        zbus::Result::Ok(())
    };
    if let Err(e) = run.await {
        tracing::debug!("not watching the network: {e}");
    }
}

/// One line about the accounts' states and the unread messages.
fn status_line(states: &[&str], unread: u64) -> String {
    let connected = states.contains(&state::CONNECTED);
    if states.is_empty() {
        return gettext("No accounts");
    }
    if !connected {
        return if states.contains(&state::CONNECTING) {
            gettext("Connecting…")
        } else {
            gettext("Can’t connect")
        };
    }
    if unread == 0 {
        return gettext("Connected");
    }
    let n = u32::try_from(unread).unwrap_or(u32::MAX);
    let text = ngettext("{count} unread message", "{count} unread messages", n);
    fill(&text, &[("count", &n.to_string())])
}

/// Keeps the Background Apps status current. Inside Flatpak only.
pub async fn keep_status(bus: zbus::Connection, accounts: Arc<Accounts>) {
    if !std::path::Path::new("/.flatpak-info").exists() {
        return;
    }
    let mut shown = String::new();
    loop {
        let (states, unread) = accounts.status().await;
        let line = status_line(&states, unread);
        if line != shown {
            let options = std::collections::HashMap::from([("message", Value::from(&line))]);
            let set = bus
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Background"),
                    "SetStatus",
                    &(options,),
                )
                .await;
            match set {
                Ok(_) => shown = line,
                Err(e) => tracing::debug!("background status not set: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::status_line;

    #[test]
    fn status_lines() {
        assert_eq!(status_line(&[], 0), "No accounts");
        assert_eq!(status_line(&["connecting"], 2), "Connecting…");
        assert_eq!(status_line(&["offline"], 0), "Can’t connect");
        assert_eq!(status_line(&["connected", "offline"], 0), "Connected");
        assert_eq!(status_line(&["connected"], 1), "1 unread message");
    }
}
