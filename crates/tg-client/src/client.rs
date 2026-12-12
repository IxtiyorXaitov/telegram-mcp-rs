//! The client: home DC connection, auth keys, initConnection, DC migration and borrowed senders
//! for other DCs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tg_crypto::{AuthKey, SafePrimeCache};
use tg_mtproto::session::{self, Entropy, Session};
use tg_mtsender::auth::{AuthKeyOpts, create_auth_key};
use tg_mtsender::{Connect, Incoming, Sender};
use tl_api::runtime::{Deserializable, Identifiable, RemoteCall, Serializable};
use tl_api::{Entities, enums, functions, types};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;

use crate::call::{CallOpts, FloodCache, RetryPolicy, call_raw};
use crate::error::Error;

/// What Telegram shows in the list of active sessions.
#[derive(Debug, Clone)]
pub struct InitParams {
    /// Application id from my.telegram.org.
    pub api_id: i32,
    /// Device model.
    pub device_model: String,
    /// Operating system version.
    pub system_version: String,
    /// Application version.
    pub app_version: String,
    /// System language code.
    pub system_lang_code: String,
    /// Language pack name (usually empty).
    pub lang_pack: String,
    /// Client language code.
    pub lang_code: String,
    /// MTProxy address and port, reported to Telegram as `inputClientProxy`.
    pub proxy: Option<(String, i32)>,
}

impl InitParams {
    /// Defaults: `PC 64bit` (or `32bit`), the OS name, this crate's version and `en`.
    #[must_use]
    pub fn new(api_id: i32) -> Self {
        let bits = if cfg!(target_pointer_width = "64") {
            "64bit"
        } else {
            "32bit"
        };
        Self {
            api_id,
            device_model: format!("PC {bits}"),
            system_version: std::env::consts::OS.to_owned(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            system_lang_code: "en".to_owned(),
            lang_pack: String::new(),
            lang_code: "en".to_owned(),
            proxy: None,
        }
    }

    /// `invokeWithLayer(LAYER, initConnection(..., query))`.
    #[must_use]
    pub fn wrap<X: Serializable + Clone>(&self, query: X) -> Vec<u8> {
        let init = functions::InitConnection {
            api_id: self.api_id,
            device_model: self.device_model.clone(),
            system_version: self.system_version.clone(),
            app_version: self.app_version.clone(),
            system_lang_code: self.system_lang_code.clone(),
            lang_pack: self.lang_pack.clone(),
            lang_code: self.lang_code.clone(),
            proxy: self.proxy.as_ref().map(|(address, port)| {
                enums::InputClientProxy::InputClientProxy(Box::new(types::InputClientProxy {
                    address: address.clone(),
                    port: *port,
                }))
            }),
            params: None,
            query,
        };
        functions::InvokeWithLayer {
            layer: tl_api::LAYER,
            query: init,
        }
        .to_bytes()
    }
}

/// Auth key state for one DC.
#[derive(Clone)]
pub struct DcAuth {
    /// The 2048-bit key.
    pub auth_key: [u8; 256],
    /// Seconds to add to the local clock.
    pub time_offset: i32,
    /// Last known server salt.
    pub salt: i64,
}

impl std::fmt::Debug for DcAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DcAuth")
            .field("time_offset", &self.time_offset)
            .finish_non_exhaustive()
    }
}

/// Where connections go. Implemented on top of the transport crate.
pub trait Network: Send + Sync + 'static {
    /// Connection factory for one DC.
    type Conn: Connect;
    /// Connector for `dc_id`, using the addresses currently known.
    fn connector(&self, dc_id: i32) -> Self::Conn;
    /// Value of the `dc` field in the handshake inner data (test DCs are `+10000`).
    fn handshake_dc(&self, dc_id: i32) -> i32;
    /// New DC addresses from `help.getConfig`.
    fn update_dc_options(&self, options: &[types::DcOption]);
}

/// Persistent state the client needs. Writes must be durable when the future completes.
pub trait Store: Send + Sync + 'static {
    /// DC of the logged-in account, if known.
    fn home_dc(&self) -> Option<i32>;
    /// Auth key of a DC.
    fn auth(&self, dc_id: i32) -> Option<DcAuth>;
    /// Saves the auth key of a DC.
    fn save_auth(&self, dc_id: i32, auth: DcAuth) -> impl Future<Output = ()> + Send;
    /// Saves the home DC.
    fn save_home_dc(&self, dc_id: i32) -> impl Future<Output = ()> + Send;
    /// Forgets the auth key of a DC (the server no longer knows it).
    fn drop_auth(&self, dc_id: i32) -> impl Future<Output = ()> + Send;
    /// Users and chats seen in an answer. The default ignores them.
    fn absorb(&self, users: &[enums::User], chats: &[enums::Chat]) {
        let _ = (users, chats);
    }
}

/// Client settings.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// initConnection parameters.
    pub init: InitParams,
    /// Retry policy for calls.
    pub retry: RetryPolicy,
    /// Driver settings (the init request is filled in by the client).
    pub sender: tg_mtsender::Config,
    /// Session settings.
    pub session: session::Config,
    /// DC to start with when the store has none.
    pub default_dc: i32,
}

impl ClientConfig {
    /// Defaults for an application id.
    #[must_use]
    pub fn new(api_id: i32) -> Self {
        Self {
            init: InitParams::new(api_id),
            retry: RetryPolicy::default(),
            sender: tg_mtsender::Config::default(),
            session: session::Config::default(),
            default_dc: 2,
        }
    }
}

struct Conn {
    dc_id: i32,
    sender: Sender,
    forwarder: JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

struct Inner<N, S> {
    cfg: ClientConfig,
    net: N,
    store: S,
    home: RwLock<Option<Arc<Conn>>>,
    others: tokio::sync::Mutex<HashMap<i32, Arc<Conn>>>,
    flood: FloodCache,
    updates: mpsc::Sender<Incoming>,
    own_updates: Mutex<Option<crate::updates::OwnUpdates>>,
    config: Mutex<Option<types::Config>>,
    authorized: AtomicBool,
    primes: Mutex<SafePrimeCache>,
}

/// A connected Telegram client. Cheap to clone.
pub struct Client<N, S> {
    inner: Arc<Inner<N, S>>,
}

impl<N, S> Clone for Client<N, S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct OsRng;

impl Entropy for OsRng {
    fn fill(&mut self, buf: &mut [u8]) {
        if getrandom::fill(buf).is_err() {
            tracing::error!("OS random number generator failed");
            std::process::abort();
        }
    }
}

/// Times a call may follow `*_MIGRATE_X` before giving up.
const MAX_MIGRATIONS: u32 = 3;

impl<N: Network, S: Store> Client<N, S> {
    /// Connects to the home DC (creating an auth key if needed) and runs initConnection.
    ///
    /// Returns the client and the stream of updates and lifecycle events from the home DC.
    ///
    /// # Errors
    /// Connection, handshake or initConnection failures.
    pub async fn connect(
        cfg: ClientConfig,
        net: N,
        store: S,
    ) -> Result<(Self, mpsc::Receiver<Incoming>), Error> {
        let (updates, rx) = mpsc::channel(cfg.sender.updates_capacity.max(1));
        let inner = Arc::new(Inner {
            cfg,
            net,
            store,
            home: RwLock::new(None),
            others: tokio::sync::Mutex::new(HashMap::new()),
            flood: FloodCache::default(),
            updates,
            config: Mutex::new(None),
            authorized: AtomicBool::new(false),
            own_updates: Mutex::new(None),
            primes: Mutex::new(SafePrimeCache::new()),
        });
        let client = Self { inner };
        let dc = client
            .inner
            .store
            .home_dc()
            .unwrap_or(client.inner.cfg.default_dc);
        let conn = client.open(dc, true).await?;
        *client.inner.home.write().await = Some(conn);
        Ok((client, rx))
    }

    /// DC of the home connection.
    pub async fn home_dc(&self) -> Option<i32> {
        self.inner.home.read().await.as_ref().map(|c| c.dc_id)
    }

    /// Whether the home connection is up right now.
    pub async fn is_connected(&self) -> bool {
        self.inner
            .home
            .read()
            .await
            .as_ref()
            .is_some_and(|c| c.sender.is_connected())
    }

    /// Last `Config` received from Telegram.
    #[must_use]
    pub fn config(&self) -> Option<types::Config> {
        self.inner
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Where answers to our own requests that carry updates go (the update runner).
    pub fn set_own_updates(&self, own: crate::updates::OwnUpdates) {
        *self
            .inner
            .own_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(own);
    }

    /// Feeds an `Updates` answer to the update runner, if one is attached.
    pub fn feed_own_updates(&self, updates: &enums::Updates) {
        let own = self
            .inner
            .own_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(own) = own.as_ref() {
            own.feed(updates.clone());
        }
    }

    /// The store the client was built with.
    #[must_use]
    pub fn store(&self) -> &S {
        &self.inner.store
    }

    /// Application id used by this client.
    #[must_use]
    pub fn api_id(&self) -> i32 {
        self.inner.cfg.init.api_id
    }

    /// Whether [`Self::set_authorized`] marked an account as logged in.
    #[must_use]
    pub fn is_authorized(&self) -> bool {
        self.inner.authorized.load(Ordering::Relaxed)
    }

    /// Marks whether an account is logged in. Affects how `PHONE_MIGRATE` and `NETWORK_MIGRATE`
    /// are handled (a logged-in client must not move).
    pub fn set_authorized(&self, yes: bool) {
        self.inner.authorized.store(yes, Ordering::Relaxed);
    }

    /// Sends a request to the home DC and decodes the answer.
    ///
    /// # Errors
    /// See [`Error`].
    pub async fn invoke<R>(&self, req: &R) -> Result<R::Return, Error>
    where
        R: RemoteCall + Identifiable,
        R::Return: Entities,
    {
        self.invoke_with(req, CallOpts::default()).await
    }

    /// [`Self::invoke`] with per-call options.
    ///
    /// # Errors
    /// See [`Error`].
    pub async fn invoke_with<R>(&self, req: &R, opts: CallOpts) -> Result<R::Return, Error>
    where
        R: RemoteCall + Identifiable,
        R::Return: Entities,
    {
        let bytes = self
            .invoke_raw(R::CONSTRUCTOR_ID, req.to_bytes(), opts)
            .await?;
        let ret = decode::<R>(&bytes)?;
        self.absorb(&ret);
        Ok(ret)
    }

    fn absorb(&self, ret: &impl Entities) {
        let (users, chats) = (ret.users(), ret.chats());
        if !users.is_empty() || !chats.is_empty() {
            self.inner.store.absorb(users, chats);
        }
    }

    /// Sends serialized bytes to the home DC, following `USER_MIGRATE` (and `PHONE_MIGRATE` /
    /// `NETWORK_MIGRATE` while logged out).
    ///
    /// # Errors
    /// See [`Error`].
    pub async fn invoke_raw(
        &self,
        ctor: u32,
        body: Vec<u8>,
        opts: CallOpts,
    ) -> Result<Vec<u8>, Error> {
        let mut migrations = 0u32;
        loop {
            let conn = self.home().await?;
            let res = call_raw(
                &conn.sender,
                &self.inner.flood,
                &self.inner.cfg.retry,
                ctor,
                body.clone(),
                opts,
            )
            .await;
            let Err(Error::Rpc(e)) = &res else { return res };
            let follow = match e.class_name {
                "UserMigrateError" => true,
                "PhoneMigrateError" | "NetworkMigrateError" => {
                    !self.inner.authorized.load(Ordering::Relaxed)
                }
                _ => false,
            };
            let Some(dc) = e
                .migrate_dc()
                .filter(|_| follow && migrations < MAX_MIGRATIONS)
            else {
                return res;
            };
            migrations = migrations.saturating_add(1);
            tracing::info!(from = conn.dc_id, to = dc, "switching home DC");
            self.switch_home(dc).await?;
        }
    }

    /// Sends a request to another DC, importing the authorization there first if needed.
    ///
    /// # Errors
    /// See [`Error`].
    pub async fn invoke_in_dc<R>(&self, dc_id: i32, req: &R) -> Result<R::Return, Error>
    where
        R: RemoteCall + Identifiable,
        R::Return: Entities,
    {
        let conn = self.borrow(dc_id).await?;
        let bytes = call_raw(
            &conn.sender,
            &self.inner.flood,
            &self.inner.cfg.retry,
            R::CONSTRUCTOR_ID,
            req.to_bytes(),
            CallOpts::default(),
        )
        .await?;
        let ret = decode::<R>(&bytes)?;
        self.absorb(&ret);
        Ok(ret)
    }

    /// Closes every connection.
    pub async fn disconnect(&self) {
        let home = self.inner.home.write().await.take();
        let others: Vec<Arc<Conn>> = self
            .inner
            .others
            .lock()
            .await
            .drain()
            .map(|(_, c)| c)
            .collect();
        for conn in home.into_iter().chain(others) {
            conn.sender.disconnect().await;
        }
    }

    /// The home connection. One that gave up reconnecting (the network was down longer than
    /// its retries) is opened again, so a long outage does not leave the client dead.
    async fn home(&self) -> Result<Arc<Conn>, Error> {
        let current = self
            .inner
            .home
            .read()
            .await
            .clone()
            .ok_or(Error::Closed(tg_mtsender::Closed::Disconnected))?;
        if !matches!(
            current.sender.state(),
            tg_mtsender::ConnState::Closed(tg_mtsender::Closed::ConnectFailed(_))
        ) {
            return Ok(current);
        }
        let mut home = self.inner.home.write().await;
        match home.as_ref() {
            // Another call reopened it meanwhile.
            Some(c) if !Arc::ptr_eq(c, &current) => return Ok(Arc::clone(c)),
            Some(_) => {}
            None => return Err(Error::Closed(tg_mtsender::Closed::Disconnected)),
        }
        tracing::info!(
            dc = current.dc_id,
            "reconnecting after the connection gave up"
        );
        let conn = self.open(current.dc_id, true).await?;
        *home = Some(Arc::clone(&conn));
        drop(home);
        // Updates missed while offline are fetched as after any reconnect.
        let _ = self.inner.updates.try_send(Incoming::Reconnected);
        Ok(conn)
    }

    /// Makes `dc` the home DC (used by QR login when the token lives elsewhere).
    ///
    /// # Errors
    /// Connection failures.
    pub async fn switch_home_dc(&self, dc: i32) -> Result<(), Error> {
        self.switch_home(dc).await
    }

    async fn switch_home(&self, dc: i32) -> Result<(), Error> {
        let mut home = self.inner.home.write().await;
        if home.as_ref().is_some_and(|c| c.dc_id == dc) {
            return Ok(());
        }
        let conn = self.open(dc, true).await?;
        if let Some(old) = home.replace(conn) {
            old.sender.disconnect().await;
        }
        drop(home);
        self.inner.store.save_home_dc(dc).await;
        Ok(())
    }

    async fn borrow(&self, dc: i32) -> Result<Arc<Conn>, Error> {
        let mut others = self.inner.others.lock().await;
        if let Some(c) = others.get(&dc)
            && !matches!(c.sender.state(), tg_mtsender::ConnState::Closed(_))
        {
            return Ok(Arc::clone(c));
        }
        let had_key = self.inner.store.auth(dc).is_some();
        let conn = self.open(dc, false).await?;
        if !had_key && self.inner.authorized.load(Ordering::Relaxed) {
            let exported = self
                .invoke(&functions::auth::ExportAuthorization { dc_id: dc })
                .await?;
            let enums::auth::ExportedAuthorization::ExportedAuthorization(e) = exported else {
                return Err(Error::Decode(
                    "unexpected exportAuthorization answer".into(),
                ));
            };
            let import = functions::auth::ImportAuthorization {
                id: e.id,
                bytes: e.bytes,
            };
            let body = import.to_bytes();
            call_raw(
                &conn.sender,
                &self.inner.flood,
                &self.inner.cfg.retry,
                functions::auth::ImportAuthorization::CONSTRUCTOR_ID,
                body,
                CallOpts::default(),
            )
            .await?;
        }
        others.insert(dc, Arc::clone(&conn));
        Ok(conn)
    }

    /// Opens a connection to `dc`, creating its auth key if needed, and waits for
    /// initConnection to finish.
    async fn open(&self, dc: i32, home: bool) -> Result<Arc<Conn>, Error> {
        let inner = &self.inner;
        let connector = inner.net.connector(dc);
        let auth = if let Some(a) = inner.store.auth(dc) {
            a
        } else {
            let (mut r, mut w) = connector
                .connect()
                .await
                .map_err(|e| Error::Connect(e.to_string()))?;
            let opts = AuthKeyOpts {
                dc: Some(inner.net.handshake_dc(dc)),
                ..AuthKeyOpts::default()
            };
            let mut primes = std::mem::take(
                &mut *inner
                    .primes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let res = create_auth_key(&mut r, &mut w, opts, &mut primes).await;
            *inner
                .primes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = primes;
            let done = res.map_err(|e| Error::Connect(e.to_string()))?;
            let auth = DcAuth {
                auth_key: *done.auth_key.as_bytes(),
                time_offset: done.time_offset,
                salt: done.first_salt,
            };
            inner.store.save_auth(dc, auth.clone()).await;
            tracing::info!(dc, "created a new auth key");
            auth
        };
        let session = Session::new(
            AuthKey::from_bytes(auth.auth_key),
            inner.cfg.session.clone(),
            auth.time_offset,
            auth.salt,
            &mut OsRng,
        );
        let mut scfg = inner.cfg.sender.clone();
        scfg.init_request = Some(inner.cfg.init.wrap(functions::help::GetConfig));
        let (sender, mut events, _task) = tg_mtsender::spawn(connector, session, scfg);

        // The first answer to initConnection decides whether this DC is usable.
        loop {
            let Some(ev) = events.recv().await else {
                let state = sender.state();
                if matches!(
                    state,
                    tg_mtsender::ConnState::Closed(tg_mtsender::Closed::AuthKeyNotFound)
                ) {
                    inner.store.drop_auth(dc).await;
                }
                return Err(match state {
                    tg_mtsender::ConnState::Closed(c) => Error::Closed(c),
                    _ => Error::Closed(tg_mtsender::Closed::Disconnected),
                });
            };
            match ev {
                Incoming::Initialized(Ok(bytes)) => {
                    self.on_config(&bytes);
                    break;
                }
                Incoming::Initialized(Err(e)) => {
                    sender.disconnect().await;
                    return Err(e.into());
                }
                other => {
                    if home {
                        let _ = inner.updates.try_send(other);
                    }
                }
            }
        }

        let weak = Arc::downgrade(&self.inner);
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                let client = Self { inner };
                client.on_event(dc, home, ev).await;
            }
        });
        Ok(Arc::new(Conn {
            dc_id: dc,
            sender,
            forwarder,
        }))
    }

    fn on_config(&self, bytes: &[u8]) {
        match enums::Config::from_bytes(bytes) {
            Ok(enums::Config::Config(cfg)) => {
                self.inner.net.update_dc_options(
                    &cfg.dc_options
                        .iter()
                        .filter_map(|o| {
                            let enums::DcOption::DcOption(o) = o else {
                                return None;
                            };
                            Some((**o).clone())
                        })
                        .collect::<Vec<_>>(),
                );
                *self
                    .inner
                    .config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(*cfg);
            }
            Ok(_) => tracing::warn!("unexpected help.getConfig answer"),
            Err(e) => tracing::warn!(error = %e, "could not decode help.getConfig answer"),
        }
    }

    async fn on_event(&self, dc: i32, home: bool, ev: Incoming) {
        match ev {
            Incoming::SaltChanged(salt) => {
                if let Some(mut a) = self.inner.store.auth(dc) {
                    a.salt = salt;
                    self.inner.store.save_auth(dc, a).await;
                }
            }
            Incoming::TimeOffsetChanged(t) => {
                if let Some(mut a) = self.inner.store.auth(dc) {
                    a.time_offset = t;
                    self.inner.store.save_auth(dc, a).await;
                }
            }
            Incoming::Initialized(Ok(bytes)) => self.on_config(&bytes),
            Incoming::Initialized(Err(e)) => {
                tracing::warn!(error = %e, dc, "initConnection failed");
            }
            other if home => {
                if self.inner.updates.send(other).await.is_err() {
                    tracing::debug!("update receiver dropped");
                }
            }
            _ => {}
        }
    }
}

/// Raw-bytes request whose answer is decoded later, for callers that already serialized.
pub type Raw<R> = tl_api::runtime::RawRequest<R>;

impl<N, S> std::fmt::Debug for Client<N, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

use std::fmt::Write as _;

/// Decodes the answer to `R`, logging where the bytes stop matching the schema.
fn decode<R: RemoteCall>(bytes: &[u8]) -> Result<R::Return, Error> {
    R::Return::from_bytes(bytes).map_err(|e| {
        let head = bytes.iter().take(32).fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
        tracing::debug!(
            request = std::any::type_name::<R>(),
            len = bytes.len(),
            head,
            error = %e,
            "answer does not match the schema"
        );
        Error::from(e)
    })
}
