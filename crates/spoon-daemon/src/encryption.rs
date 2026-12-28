//! `net.dunevent.Spoon.Encryption`: trusting this device, and unlocking old
//! messages.

use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use matrix_sdk::Client;
use matrix_sdk::encryption::recovery::{IdentityResetHandle, RecoveryError, RecoveryState};
use matrix_sdk::encryption::verification::{
    QrVerification, QrVerificationData, QrVerificationState, SasState, SasVerification,
    Verification, VerificationRequest, VerificationRequestState,
};
use matrix_sdk::encryption::{CrossSigningResetAuthType, VerificationState};
use matrix_sdk::ruma::api::client::to_device::send_event_to_device::v3::Request;
use matrix_sdk::ruma::api::client::uiaa::{
    AuthData, MatrixUserIdentifier, OAuth, Password, UserIdentifier,
};
use matrix_sdk::ruma::events::ToDeviceEventType;
use matrix_sdk::ruma::events::key::verification::VerificationMethod;
use matrix_sdk::ruma::events::key::verification::accept::OriginalSyncKeyVerificationAcceptEvent;
use matrix_sdk::ruma::events::key::verification::key::OriginalSyncKeyVerificationKeyEvent;
use matrix_sdk::ruma::events::key::verification::mac::OriginalSyncKeyVerificationMacEvent;
use matrix_sdk::ruma::events::key::verification::ready::OriginalSyncKeyVerificationReadyEvent;
use matrix_sdk::ruma::events::key::verification::request::ToDeviceKeyVerificationRequestEvent;
use matrix_sdk::ruma::events::key::verification::start::OriginalSyncKeyVerificationStartEvent;
use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::to_device::DeviceIdOrAllDevices;
use matrix_sdk::ruma::{TransactionId, UserId};
use matrix_sdk_base::crypto::KeyExportError;
use matrix_sdk_base::crypto::matrix_sdk_qrcode::qrcode::Color as QrColor;
use spoon_dbus::{ENCRYPTION_API_VERSION, verification};
use tokio::task::{JoinHandle, JoinSet};
use zbus::message::Header;
use zbus::zvariant::{ObjectPath, OwnedFd};

use crate::access;
use crate::i18n::gettext;
use crate::media::memory_file;
use crate::problem::failed;

/// Where a file in memory can be opened by its name.
fn path_of(file: &OwnedFd) -> std::path::PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

pub struct Encryption {
    client: Client,
    bus: zbus::Connection,
    path: ObjectPath<'static>,
    verified: bool,
    recovery: &'static str,
    state: &'static str,
    /// Who the verification is with, "" for the user's own devices.
    with: String,
    emojis: Vec<(String, String)>,
    request: Option<VerificationRequest>,
    sas: Option<SasVerification>,
    /// Verifying by a code, shown or scanned.
    code: Option<QrVerification>,
    qr: (u32, Vec<u8>),
    can_scan: bool,
    /// Starting over, until the user approves it.
    reset: Option<Arc<IdentityResetHandle>>,
    /// Follows the verification under way.
    flow: Option<JoinHandle<()>>,
}

impl Drop for Encryption {
    fn drop(&mut self) {
        if let Some(flow) = &self.flow {
            flow.abort();
        }
    }
}

fn recovery_name(state: RecoveryState) -> &'static str {
    match state {
        RecoveryState::Unknown => "unknown",
        RecoveryState::Enabled => "enabled",
        RecoveryState::Disabled => "disabled",
        RecoveryState::Incomplete => "incomplete",
    }
}

/// Puts the interface on the bus. What keeps it current ends when the
/// returned set is dropped.
pub async fn start(
    bus: &zbus::Connection,
    client: &Client,
    path: &ObjectPath<'static>,
) -> zbus::Result<JoinSet<()>> {
    let encryption = client.encryption();
    let mut verified = encryption.verification_state();
    let mut recovery = Box::pin(encryption.recovery().state_stream());
    bus.object_server()
        .at(
            path,
            Encryption {
                client: client.clone(),
                bus: bus.clone(),
                path: path.clone(),
                verified: verified.get() == VerificationState::Verified,
                recovery: recovery_name(encryption.recovery().state()),
                state: verification::NONE,
                with: String::new(),
                emojis: Vec::new(),
                request: None,
                sas: None,
                code: None,
                qr: Default::default(),
                can_scan: false,
                reset: None,
                flow: None,
            },
        )
        .await?;
    let mut tasks = JoinSet::new();
    {
        let (bus, path) = (bus.clone(), path.clone());
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    Some(state) = verified.next() => {
                        let now = state == VerificationState::Verified;
                        let Some(iface) = interface(&bus, &path).await else { return };
                        let mut this = iface.get_mut().await;
                        if this.verified != now {
                            this.verified = now;
                            let _ = this.verified_changed(iface.signal_emitter()).await;
                        }
                    }
                    Some(state) = recovery.next() => {
                        let now = recovery_name(state);
                        let Some(iface) = interface(&bus, &path).await else { return };
                        let mut this = iface.get_mut().await;
                        if this.recovery != now {
                            this.recovery = now;
                            let _ = this.recovery_changed(iface.signal_emitter()).await;
                        }
                    }
                    else => return,
                }
            }
        });
    }
    // Another of the user's devices wants to verify, or someone else.
    let at = (bus.clone(), path.clone());
    let devices = client.add_event_handler(
        move |event: ToDeviceKeyVerificationRequestEvent, client: Client| {
            let (bus, path) = at.clone();
            async move {
                if client.user_id() == Some(&event.sender) {
                    let id = event.content.transaction_id;
                    asked(&bus, &path, &client, &event.sender, id.as_str()).await;
                }
            }
        },
    );
    let at = (bus.clone(), path.clone());
    let people =
        client.add_event_handler(move |event: OriginalSyncRoomMessageEvent, client: Client| {
            let (bus, path) = at.clone();
            async move {
                if let MessageType::VerificationRequest(request) = &event.content.msgtype
                    && client.user_id() == Some(&request.to)
                    && client.user_id() != Some(&event.sender)
                {
                    let id = event.event_id.as_str();
                    asked(&bus, &path, &client, &event.sender, id).await;
                }
            }
        });
    // Verifying someone else goes through the room; see `flush`.
    macro_rules! flush_after {
        ($event:ty) => {
            client.add_event_handler(async |event: $event, client: Client| {
                if client.user_id() != Some(&event.sender) {
                    flush(&client).await;
                }
            })
        };
    }
    let guards = [
        devices,
        people,
        flush_after!(OriginalSyncKeyVerificationReadyEvent),
        flush_after!(OriginalSyncKeyVerificationStartEvent),
        flush_after!(OriginalSyncKeyVerificationAcceptEvent),
        flush_after!(OriginalSyncKeyVerificationKeyEvent),
        flush_after!(OriginalSyncKeyVerificationMacEvent),
    ]
    .map(|handler| client.event_handler_drop_guard(handler));
    tasks.spawn(async move {
        let _guards = guards;
        std::future::pending::<()>().await;
    });
    Ok(tasks)
}

/// Whether a verification is under way.
pub async fn busy(bus: &zbus::Connection, path: &ObjectPath<'_>) -> bool {
    let Ok(iface) = bus.object_server().interface::<_, Encryption>(path).await else {
        return false;
    };
    let this = iface.get().await;
    this.flow.as_ref().is_some_and(|f| !f.is_finished())
}

/// Sends the replies that verifying someone in a room calls for.
///
/// The SDK sends them when its encryption sync gets a response, which for
/// what arrives through a room can take half a minute. A message from this
/// device to itself brings one at once.
async fn flush(client: &Client) {
    let (Some(user), Some(device)) = (client.user_id(), client.device_id()) else {
        return;
    };
    let nothing = Raw::from_json_string("{}".to_owned()).expect("valid JSON");
    let to = BTreeMap::from([(
        user.to_owned(),
        BTreeMap::from([(DeviceIdOrAllDevices::DeviceId(device.to_owned()), nothing)]),
    )]);
    let request = Request::new_raw(
        ToDeviceEventType::from("net.dunevent.spoon.flush"),
        TransactionId::new(),
        to,
    );
    if let Err(e) = client.send(request).await {
        tracing::debug!("could not hurry the encryption sync: {e}");
    }
}

/// Someone asks to verify, unless that was too long ago.
async fn asked(
    bus: &zbus::Connection,
    path: &ObjectPath<'static>,
    client: &Client,
    who: &UserId,
    id: &str,
) {
    let request = client.encryption().get_verification_request(who, id).await;
    if let (Some(request), Some(iface)) = (request, interface(bus, path).await) {
        let mut this = iface.get_mut().await;
        // One at a time.
        if !matches!(
            this.state,
            verification::WAITING | verification::COMPARE | verification::REQUESTED
        ) {
            this.begin(request, verification::REQUESTED).await;
        }
    }
}

async fn interface(
    bus: &zbus::Connection,
    path: &ObjectPath<'static>,
) -> Option<zbus::object_server::InterfaceRef<Encryption>> {
    bus.object_server().interface(path).await.ok()
}

impl Encryption {
    async fn set(&mut self, state: &'static str, emojis: Vec<(String, String)>) {
        self.state = state;
        self.emojis = emojis;
        if matches!(state, verification::DONE | verification::CANCELLED) {
            self.request = None;
            self.sas = None;
        }
        if let Ok(emitter) = zbus::object_server::SignalEmitter::new(&self.bus, &self.path) {
            // The emojis first: whoever waits for the state finds them there.
            let _ = self.emojis_changed(&emitter).await;
            let _ = self.qr_changed(&emitter).await;
            let _ = self.can_scan_changed(&emitter).await;
            let _ = self.verification_changed(&emitter).await;
        }
    }

    /// The request, while it's open how to go about it.
    fn choosing(&self) -> zbus::fdo::Result<VerificationRequest> {
        let request = self.request.clone();
        request
            .filter(|_| self.state == verification::CHOOSE)
            .ok_or_else(|| failed("nothing to choose"))
    }

    async fn begin(&mut self, request: VerificationRequest, state: &'static str) {
        if let Some(flow) = self.flow.take() {
            flow.abort();
        }
        self.with = match request.is_self_verification() {
            true => String::new(),
            false => request.other_user_id().to_string(),
        };
        self.request = Some(request.clone());
        self.sas = None;
        self.code = None;
        self.qr = Default::default();
        self.can_scan = false;
        self.set(state, Vec::new()).await;
        self.flow = Some(tokio::spawn(follow(
            self.client.clone(),
            self.bus.clone(),
            self.path.clone(),
            request,
        )));
    }
}

/// The ways of verifying that Spoon knows.
fn methods() -> Vec<VerificationMethod> {
    vec![
        VerificationMethod::SasV1,
        VerificationMethod::QrCodeShowV1,
        VerificationMethod::QrCodeScanV1,
        VerificationMethod::ReciprocateV1,
    ]
}

/// Follows a verification to its end.
async fn follow(
    client: Client,
    bus: zbus::Connection,
    path: ObjectPath<'static>,
    request: VerificationRequest,
) {
    let set = async |state, emojis, sas: Option<SasVerification>| {
        if let Some(iface) = interface(&bus, &path).await {
            let mut this = iface.get_mut().await;
            if sas.is_some() {
                this.sas = sas;
            }
            this.set(state, emojis).await;
        }
    };
    // Signed is one thing; knowing it takes asking the server again.
    let settle = async || {
        for _ in 0..20 {
            if request.is_self_verification() {
                return;
            }
            flush(&client).await;
            let who = request.other_user_id();
            let known = client.encryption().request_user_identity(who).await;
            if matches!(known, Ok(Some(identity)) if identity.is_verified()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    // Keeps how a code is getting on.
    let keep = async |code: &QrVerification| {
        if let Some(iface) = interface(&bus, &path).await {
            iface.get_mut().await.code = Some(code.clone());
        }
    };
    let changes = futures_util::stream::once(async { request.state() }).chain(request.changes());
    let mut changes = Box::pin(changes);
    let mut code_changes = futures_util::stream::pending::<QrVerificationState>().boxed();
    let mut ready = false;
    let sas = loop {
        tokio::select! {
            state = changes.next() => match state {
                Some(VerificationRequestState::Ready { .. }) if !ready => {
                    ready = true;
                    let code = request.generate_qr_code().await.unwrap_or_else(|e| {
                        tracing::warn!("could not make a code: {e}");
                        None
                    });
                    let theirs = request.their_supported_methods().unwrap_or_default();
                    let can_scan = theirs.contains(&VerificationMethod::QrCodeShowV1);
                    if code.is_none() && !can_scan {
                        // Only emojis, then. Both sides may start; the
                        // protocol settles who did.
                        if request.we_started() {
                            match request.start_sas().await {
                                Ok(Some(sas)) => break sas,
                                Ok(None) => {}
                                Err(e) => {
                                    tracing::warn!("could not start comparing emojis: {e}");
                                }
                            }
                        }
                        continue;
                    }
                    let squares = code.as_ref().and_then(|c| c.to_qr_code().ok());
                    if let Some(iface) = interface(&bus, &path).await {
                        let mut this = iface.get_mut().await;
                        this.can_scan = can_scan;
                        this.qr = squares.map_or_else(Default::default, |q| {
                            let dark = |c| u8::from(c == QrColor::Dark);
                            (q.width() as u32, q.into_colors().into_iter().map(dark).collect())
                        });
                        this.set(verification::CHOOSE, Vec::new()).await;
                    }
                    if let Some(code) = code {
                        keep(&code).await;
                        code_changes = code.changes().boxed();
                    }
                }
                Some(VerificationRequestState::Transitioned {
                    verification: Verification::SasV1(sas),
                }) => {
                    if let Err(e) = sas.accept().await {
                        tracing::warn!("could not accept comparing emojis: {e}");
                    }
                    break sas;
                }
                // Their code, scanned here, takes the place of the one shown.
                Some(VerificationRequestState::Transitioned {
                    verification: Verification::QrV1(code),
                }) if matches!(code.state(), QrVerificationState::Reciprocated) => {
                    keep(&code).await;
                    code_changes = code.changes().boxed();
                    set(verification::WAITING, Vec::new(), None).await;
                }
                Some(VerificationRequestState::Done) => {
                    settle().await;
                    return set(verification::DONE, Vec::new(), None).await;
                }
                Some(VerificationRequestState::Cancelled(_)) | None => {
                    return set(verification::CANCELLED, Vec::new(), None).await;
                }
                _ => {}
            },
            Some(state) = code_changes.next() => match state {
                QrVerificationState::Scanned => {
                    set(verification::SCANNED, Vec::new(), None).await;
                }
                QrVerificationState::Done { .. } => {
                    settle().await;
                    return set(verification::DONE, Vec::new(), None).await;
                }
                // Also when it's to be emojis after all.
                QrVerificationState::Cancelled(_) if request.is_cancelled() => {
                    return set(verification::CANCELLED, Vec::new(), None).await;
                }
                _ => {}
            },
        }
    };
    let mut changes = Box::pin(sas.changes());
    let mut state = Some(sas.state());
    loop {
        match state {
            Some(SasState::KeysExchanged { emojis, .. }) => {
                let emojis = emojis
                    .map(|e| {
                        e.emojis
                            .iter()
                            .map(|e| (e.symbol.to_owned(), e.description.to_owned()))
                            .collect()
                    })
                    .unwrap_or_default();
                set(verification::COMPARE, emojis, Some(sas.clone())).await;
            }
            Some(SasState::Done { .. }) => {
                settle().await;
                return set(verification::DONE, Vec::new(), None).await;
            }
            Some(SasState::Cancelled(_)) | None => {
                return set(verification::CANCELLED, Vec::new(), None).await;
            }
            _ => {}
        }
        state = changes.next().await;
    }
}

#[zbus::interface(name = "net.dunevent.Spoon.Encryption")]
impl Encryption {
    #[zbus(property)]
    fn verified(&self) -> bool {
        self.verified
    }

    #[zbus(property)]
    fn recovery(&self) -> &str {
        self.recovery
    }

    async fn recover(
        &self,
        #[zbus(header)] header: Header<'_>,
        key: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        self.client
            .encryption()
            .recovery()
            .recover(key.trim())
            .await
            .map_err(failed)
    }

    async fn enable_recovery(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        // Making a new key would lock the user's other devices out of the old.
        // Asked of the library itself: it takes a moment until `self` knows.
        let recovery = self.client.encryption().recovery();
        if recovery.state() != RecoveryState::Disabled {
            return Err(failed("recovery is already set up, or not known yet"));
        }
        recovery.enable().await.map_err(failed)
    }

    async fn export_keys(
        &self,
        #[zbus(header)] header: Header<'_>,
        passphrase: &str,
    ) -> zbus::fdo::Result<(OwnedFd, u32)> {
        let _working = access::check(&header)?;
        if passphrase.is_empty() {
            return Err(failed("no passphrase"));
        }
        // Written to memory: only the window may write where the user chose.
        let file = memory_file(&[]).map_err(failed)?;
        let mut count = 0;
        self.client
            .encryption()
            .export_room_keys(path_of(&file), passphrase, |_| {
                count += 1;
                true
            })
            .await
            .map_err(failed)?;
        Ok((file, count))
    }

    async fn import_keys(
        &self,
        #[zbus(header)] header: Header<'_>,
        path: &str,
        passphrase: &str,
    ) -> zbus::fdo::Result<(u32, u32)> {
        let _working = access::check(&header)?;
        let encryption = self.client.encryption();
        let done = encryption.import_room_keys(path.into(), passphrase).await;
        let done = done.map_err(|e| {
            // Its type can't be named from here, but what's in it can.
            let is = |known: KeyExportError| known.to_string() == e.to_string();
            if is(KeyExportError::InvalidMac) {
                failed(gettext("That’s not the passphrase of this file"))
            } else if is(KeyExportError::InvalidHeaders) {
                failed(gettext("There are no encryption keys in this file"))
            } else {
                failed(e)
            }
        })?;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Ok((count(done.imported_count), count(done.total_count)))
    }

    async fn begin_reset(
        &mut self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        let recovery = self.client.encryption().recovery();
        let handle = recovery.reset_identity().await.map_err(failed)?;
        let page = match handle.as_ref().map(|h| h.auth_type()) {
            Some(CrossSigningResetAuthType::OAuth(info)) => info.approval_url.to_string(),
            _ => String::new(),
        };
        // None if the server asked for nothing: it's done already.
        self.reset = handle.map(Arc::new);
        Ok(page)
    }

    async fn finish_reset(
        &self,
        #[zbus(header)] header: Header<'_>,
        password: &str,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        if let Some(handle) = &self.reset {
            let auth = match handle.auth_type() {
                CrossSigningResetAuthType::OAuth(info) => {
                    let mut auth = OAuth::new();
                    auth.session = Some(info.session.clone());
                    AuthData::OAuth(auth)
                }
                CrossSigningResetAuthType::Uiaa(info) => {
                    let me = self.client.user_id().map(ToString::to_string);
                    let who = MatrixUserIdentifier::new(me.unwrap_or_default());
                    let mut auth = Password::new(UserIdentifier::Matrix(who), password.to_owned());
                    auth.session = Some(info.session().to_owned());
                    AuthData::Password(auth)
                }
            };
            handle.reset(auth).await.map_err(|e| match e {
                RecoveryError::Sdk(e) if e.as_uiaa_response().is_some() => {
                    failed(gettext("That’s not the password"))
                }
                e => failed(e),
            })?;
        }
        let recovery = self.client.encryption().recovery();
        recovery.enable().await.map_err(failed)
    }

    async fn cancel_reset(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if let Some(handle) = &self.reset {
            handle.cancel().await;
        }
        Ok(())
    }

    async fn start_verification(
        &mut self,
        #[zbus(header)] header: Header<'_>,
        user_id: &str,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let own = user_id.is_empty();
        let user = if own {
            let me = self.client.user_id();
            me.ok_or_else(|| failed("not signed in"))?.to_owned()
        } else {
            UserId::parse(user_id).map_err(failed)?
        };
        let identity = self
            .client
            .encryption()
            .request_user_identity(&user)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                failed(if own {
                    gettext("This account has no other device to verify with")
                } else {
                    gettext("Their account isn’t set up for verification")
                })
            })?;
        let request = identity
            .request_verification_with_methods(methods())
            .await
            .map_err(failed)?;
        self.begin(request, verification::WAITING).await;
        Ok(())
    }

    async fn accept_verification(
        &mut self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let request = self
            .request
            .clone()
            .filter(|_| self.state == verification::REQUESTED)
            .ok_or_else(|| failed("nothing to accept"))?;
        request
            .accept_with_methods(methods())
            .await
            .map_err(failed)?;
        self.set(verification::WAITING, Vec::new()).await;
        Ok(())
    }

    async fn compare_emojis(&self, #[zbus(header)] header: Header<'_>) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let request = self.choosing()?;
        // What follows it takes it from here.
        request.start_sas().await.map_err(failed)?;
        Ok(())
    }

    async fn scan(
        &self,
        #[zbus(header)] header: Header<'_>,
        data: Vec<u8>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        let request = self.choosing()?;
        let wrong = || failed(gettext("That’s not the code for this verification"));
        let data = QrVerificationData::from_bytes(&data).map_err(|_| wrong())?;
        let code = request.scan_qr_code(data).await.map_err(|e| {
            tracing::info!("a code that doesn't fit: {e}");
            wrong()
        })?;
        code.map(|_| ()).ok_or_else(wrong)
    }

    async fn confirm_verification(
        &mut self,
        #[zbus(header)] header: Header<'_>,
        matches: bool,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if self.state == verification::SCANNED
            && let Some(code) = self.code.clone()
        {
            if matches {
                code.confirm().await.map_err(failed)?;
                self.set(verification::WAITING, Vec::new()).await;
            } else {
                code.cancel().await.map_err(failed)?;
            }
            return Ok(());
        }
        let sas = self
            .sas
            .clone()
            .filter(|_| self.state == verification::COMPARE)
            .ok_or_else(|| failed("nothing to confirm"))?;
        if matches {
            sas.confirm().await.map_err(failed)?;
            self.set(verification::WAITING, Vec::new()).await;
        } else {
            sas.mismatch().await.map_err(failed)?;
        }
        Ok(())
    }

    async fn cancel_verification(
        &mut self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _working = access::check(&header)?;
        if let Some(sas) = &self.sas {
            sas.cancel().await.map_err(failed)?;
        } else if let Some(request) = &self.request {
            request.cancel().await.map_err(failed)?;
        }
        Ok(())
    }

    #[zbus(property)]
    fn verification(&self) -> &str {
        self.state
    }

    async fn get_verification_partner(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let _working = access::check(&header)?;
        Ok(self.with.clone())
    }

    #[zbus(property)]
    fn qr(&self) -> (u32, Vec<u8>) {
        self.qr.clone()
    }

    #[zbus(property)]
    fn can_scan(&self) -> bool {
        self.can_scan
    }

    #[zbus(property)]
    fn emojis(&self) -> Vec<(String, String)> {
        self.emojis.clone()
    }

    /// Version of this interface.
    #[zbus(property)]
    fn api_version(&self) -> u32 {
        ENCRYPTION_API_VERSION
    }
}
