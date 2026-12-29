use crate::boltz::{InvoiceCreated, InvoiceError, SwapStatus, WsRequest, WsResponse};
use crate::error::Error;
use crate::util::{ensure_rustls_crypto_provider, sleep};
use futures_util::{SinkExt, StreamExt};
use log::{debug, error, info, trace, warn};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};
use tokio_tungstenite_wasm::{connect, connect_with_protocols, Message, WebSocketStream};

use super::boltz::{ErrorResponse, InvoiceRequest, InvoiceRequestParams, SubscribeRequest};

struct BoltzWsConnection {
    ws: WebSocketStream,
}

struct RequestPacket {
    ws_request: WsRequest,
    response_sender: oneshot::Sender<Result<(), Error>>,
}

impl BoltzWsConnection {
    async fn new(url: &str, protocols: Option<&[&str]>) -> Result<Self, Error> {
        ensure_rustls_crypto_provider();

        let ws = if let Some(protocols) = protocols {
            connect_with_protocols(url, protocols).await?
        } else {
            connect(url).await?
        };
        Ok(Self { ws })
    }

    async fn send_request(&mut self, ws_request: &WsRequest) -> Result<(), Error> {
        let t = serde_json::to_string(ws_request)?;
        self.ws.send(Message::text(t)).await?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct BoltzWsConfig {
    pub keep_alive_interval: Duration,
    pub reconnect_delay: Duration,
    pub subscription_timeout: Duration,
    pub protocols: Option<Vec<String>>,
}

impl Default for BoltzWsConfig {
    fn default() -> Self {
        Self {
            keep_alive_interval: Duration::from_secs(15),
            reconnect_delay: Duration::from_secs(2),
            subscription_timeout: Duration::from_secs(5),
            protocols: None,
        }
    }
}

const MIN_RECONNECT_DELAY: Duration = Duration::from_millis(100);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);

fn reconnect_backoff(configured: Duration, retry: u32, jitter: Duration) -> Duration {
    let base = configured.max(MIN_RECONNECT_DELAY);
    let cap = base.max(MAX_RECONNECT_DELAY);
    let multiplier = 1_u32.checked_shl(retry.min(31)).unwrap_or(u32::MAX);
    let delay = base.saturating_mul(multiplier).min(cap);
    let headroom = cap.saturating_sub(delay);

    delay.saturating_add(jitter.min(base).min(headroom))
}

fn reconnect_jitter(max: Duration) -> Duration {
    let max_millis = max.as_millis().min(u64::MAX.saturating_sub(1) as u128) as u64;
    if max_millis == 0 {
        return Duration::ZERO;
    }

    let mut random = [0_u8; 8];
    if getrandom::getrandom(&mut random).is_err() {
        return Duration::ZERO;
    }

    Duration::from_millis(u64::from_le_bytes(random) % (max_millis + 1))
}

struct BoltzWsState {
    // broadcasts the ids after we got a successful subscription response from boltz
    subscription_notifier: broadcast::Sender<String>,
    pending_subscriptions: Mutex<HashMap<String, SubscribeRequest>>,
    subscriptions: Mutex<HashMap<String, SubscribeRequest>>,

    // communication channel for the requests to the websocket task.
    request_sender: mpsc::Sender<RequestPacket>,
    request_receiver: Mutex<mpsc::Receiver<RequestPacket>>,

    error_notifier: broadcast::Sender<ErrorResponse>,
    invoice_request_notifier: broadcast::Sender<InvoiceRequest>,
    update_notifier: broadcast::Sender<SwapStatus>,

    shutdown_sender: watch::Sender<bool>,
    restart_sender: Mutex<Option<oneshot::Sender<()>>>,
    connected: AtomicBool,
}

pub struct BoltzWsApi {
    pub ws_url: String,
    pub config: BoltzWsConfig,
    state: Arc<BoltzWsState>,
}

impl BoltzWsApi {
    pub fn new(ws_url: String, config: BoltzWsConfig) -> Self {
        let (request_sender, request_receiver) = mpsc::channel(16);
        let (error_notifier, _) = broadcast::channel(16);
        let (invoice_request_notifier, _) = broadcast::channel(16);
        let (update_notifier, _) = broadcast::channel(16);
        let (subscription_notifier, _) = broadcast::channel(16);
        let (shutdown_sender, _) = watch::channel(false);
        Self {
            ws_url,
            config,
            state: Arc::new(BoltzWsState {
                pending_subscriptions: Mutex::new(HashMap::new()),
                subscriptions: Mutex::new(HashMap::new()),
                request_sender,
                request_receiver: Mutex::new(request_receiver),
                subscription_notifier,
                error_notifier,
                invoice_request_notifier,
                update_notifier,
                shutdown_sender,
                restart_sender: Mutex::new(None),
                connected: AtomicBool::new(false),
            }),
        }
    }

    /// Stop [`Self::run_ws_loop`]: it closes the socket, stops reconnecting
    /// and returns. A stopped stream stays stopped; make a new one to watch
    /// again.
    pub async fn shutdown(&self) {
        self.state.shutdown_sender.send_replace(true);
    }

    pub async fn is_connected(&self) -> bool {
        self.state.connected.load(Ordering::SeqCst)
    }

    pub async fn is_tracking(&self, id: &str) -> bool {
        self.state.subscriptions.lock().await.contains_key(id)
    }

    pub async fn reconnect(&self) -> Result<(), Error> {
        if let Some(sender) = self.state.restart_sender.lock().await.take() {
            sender
                .send(())
                .map_err(|_| Error::Generic("Failed to send restart signal".to_string()))
        } else {
            Err(Error::Generic("Not connected".to_string()))
        }
    }

    pub fn errors(&self) -> broadcast::Receiver<ErrorResponse> {
        self.state.error_notifier.subscribe()
    }

    /// Returns a receiver for swap status updates.
    ///
    /// Create the receiver before calling [`Self::subscribe_swap`]. The server can send the
    /// current swap status immediately, and broadcast receivers do not replay updates emitted
    /// before they were created.
    pub fn updates(&self) -> broadcast::Receiver<SwapStatus> {
        self.state.update_notifier.subscribe()
    }

    pub fn invoice_requests(&self) -> broadcast::Receiver<InvoiceRequest> {
        self.state.invoice_request_notifier.subscribe()
    }

    pub async fn swap_ids(&self) -> HashSet<String> {
        self.state
            .subscriptions
            .lock()
            .await
            .iter()
            .filter_map(|(id, s)| match s {
                SubscribeRequest::SwapUpdate { .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    async fn wait_for_subscription(
        response_receiver: oneshot::Receiver<Result<(), Error>>,
        mut subscriptions: broadcast::Receiver<String>,
        swap_id: &str,
    ) -> Result<(), Error> {
        // First, wait for the result from the subscribe call
        response_receiver
            .await
            .map_err(|_| Error::Generic("Failed to receive subscription response".to_string()))??;

        // Then, wait for the successful subscription response from boltz
        loop {
            if subscriptions.recv().await.map_err(|_| {
                Error::Generic("Failed to receive subscription notification".to_string())
            })? == swap_id
            {
                return Ok(());
            }
        }
    }

    pub async fn send_invoice_created(&self, id: &str, invoice: &str) -> Result<(), Error> {
        let (response_sender, response_receiver) = oneshot::channel();

        self.state
            .request_sender
            .send(RequestPacket {
                ws_request: WsRequest::Invoice(InvoiceCreated {
                    id: id.to_string(),
                    invoice: invoice.to_string(),
                }),
                response_sender,
            })
            .await
            .map_err(|e| Error::Generic(format!("Failed to send request to channel: {e:?}")))?;

        tokio::select! {
            _ = response_receiver => Ok(()),
            _ = sleep(self.config.subscription_timeout) => Err(Error::Generic("Send invoice created timeout".to_string())),
        }
    }

    pub async fn send_invoice_error(&self, id: &str, error: &str) -> Result<(), Error> {
        let (response_sender, response_receiver) = oneshot::channel();

        self.state
            .request_sender
            .send(RequestPacket {
                ws_request: WsRequest::InvoiceError(InvoiceError {
                    id: id.to_string(),
                    error: error.to_string(),
                }),
                response_sender,
            })
            .await
            .map_err(|e| Error::Generic(format!("Failed to send request to channel: {e:?}")))?;

        tokio::select! {
            _ = response_receiver => Ok(()),
            _ = sleep(self.config.subscription_timeout) => Err(Error::Generic("Send invoice error timeout".to_string())),
        }
    }

    pub async fn subscribe_offer(&self, offer: &str, signature: &str) -> Result<(), Error> {
        let ws_request = WsRequest::subscribe_invoice_request(InvoiceRequestParams {
            offer: offer.to_string(),
            signature: signature.to_string(),
        });
        match self.try_subscribe(ws_request.clone(), offer).await {
            Ok(_) => Ok(()),
            Err(e) => {
                info!(
                    "Failed to subscribe to offer {offer}, forcing reconnect and trying again: {e:?}"
                );
                self.reconnect().await?;
                self.try_subscribe(ws_request, offer).await
            }
        }
    }

    pub async fn subscribe_swap(&self, swap_id: &str) -> Result<(), Error> {
        let ws_request = WsRequest::subscribe_swap_request(swap_id);
        match self.try_subscribe(ws_request.clone(), swap_id).await {
            Ok(_) => Ok(()),
            Err(e) => {
                info!(
                    "Failed to subscribe to swap {swap_id}, forcing reconnect and trying again: {e:?}"
                );
                self.reconnect().await?;
                self.try_subscribe(ws_request, swap_id).await
            }
        }
    }

    async fn try_subscribe(&self, ws_request: WsRequest, id: &str) -> Result<(), Error> {
        let (response_sender, response_receiver) = oneshot::channel();
        let subscriptions = self.state.subscription_notifier.subscribe();

        if let WsRequest::Subscribe(subscribe_request) = &ws_request {
            let mut pending_subscriptions = self.state.pending_subscriptions.lock().await;
            pending_subscriptions.insert(id.to_string(), subscribe_request.clone());
        }

        self.state
            .request_sender
            .send(RequestPacket {
                ws_request,
                response_sender,
            })
            .await
            .map_err(|e| Error::Generic(format!("Failed to send request to channel: {e:?}")))?;

        tokio::select! {
            _ = BoltzWsApi::wait_for_subscription(response_receiver, subscriptions, id) => Ok(()),
            _ = sleep(self.config.subscription_timeout) => Err(Error::Generic("Subscription timeout".to_string())),
        }
    }

    pub async fn run_ws_loop(self: Arc<Self>) {
        let ws_url = self.ws_url.clone();
        let config = self.config.clone();
        let state = self.state.clone();
        drop(self);

        let mut shutdown_receiver = state.shutdown_sender.subscribe();
        let mut reconnect_attempt = 0_u32;

        'outer: loop {
            state.connected.store(false, Ordering::SeqCst);
            if *shutdown_receiver.borrow() {
                break 'outer;
            }

            // Set up restart channel at the start of each connection attempt
            let (restart_sender, mut restart_receiver) = oneshot::channel();
            let _ = state.restart_sender.lock().await.replace(restart_sender);

            let mut interval = Box::pin(futures_util::stream::unfold((), async |_| {
                sleep(config.keep_alive_interval).await;
                Some(((), ()))
            }));

            let protocols = config
                .protocols
                .as_ref()
                .map(|p| p.iter().map(|s| s.as_ref()).collect::<Vec<_>>());
            let connection = tokio::select! {
                connection = BoltzWsConnection::new(ws_url.as_str(), protocols.as_deref()) => connection,
                _ = shutdown_receiver.changed() => break 'outer,
            };
            let mut connection_had_activity = false;

            match connection {
                Ok(mut connection) => {
                    state.connected.store(true, Ordering::SeqCst);
                    'connected: {
                        {
                            let subscriptions = state.subscriptions.lock().await;
                            for subscribe_request in subscriptions.values() {
                                match connection
                                    .send_request(&WsRequest::Subscribe(subscribe_request.clone()))
                                    .await
                                {
                                    Ok(_) => {}
                                    Err(e) => {
                                        error!(
                                            "Error resubscribing to {subscribe_request:?}: {e:?}"
                                        );
                                        let _ = connection.ws.close().await;
                                        break 'connected;
                                    }
                                }
                            }
                        }

                        loop {
                            let mut request_receiver = state.request_receiver.lock().await;
                            tokio::select! {
                                _ = shutdown_receiver.changed() => {
                                    info!("Received shutdown signal, exiting socket loop");
                                    let _ = connection.ws.close().await;
                                    break 'outer;
                                },

                                _ = &mut restart_receiver => {
                                    info!("Received restart signal, reconnecting");
                                    break;
                                },

                                _ = interval.next() => {
                                    match connection.send_request(&WsRequest::Ping).await {
                                        Ok(_) => trace!("Sent keep-alive ping"),
                                        Err(e) => warn!("Failed to send keep-alive ping: {e:?}"),
                                    }
                                },

                                Some(request_packet) = request_receiver.recv() => {
                                    match connection.send_request(&request_packet.ws_request).await {
                                        Ok(_) => {
                                            let _ = request_packet.response_sender.send(Ok(()));
                                        }
                                        Err(e) => {
                                            error!("Failed to send request {:?}: {:?}", request_packet.ws_request, e);
                                            let _ = request_packet.response_sender.send(Err(e));
                                        }
                                    }
                                },

                                maybe_next = connection.ws.next() => match maybe_next {
                                    Some(msg) => match msg {
                                        Ok(Message::Close(_)) => {
                                            warn!("Received close msg, exiting socket loop");
                                            break;
                                        },
                                        Ok(Message::Text(payload)) => {
                                            let payload = payload.as_str();
                                            debug!("Received text msg: {payload:?}");
                                            match serde_json::from_str::<WsResponse>(payload) {
                                                // Subscribing confirmation
                                                Ok(WsResponse::Subscribe(subscribe)) => {
                                                    connection_had_activity = true;
                                                    let mut pending_subscriptions =
                                                        state.pending_subscriptions.lock().await;
                                                    let mut subscriptions =
                                                        state.subscriptions.lock().await;
                                                    for id in subscribe.args {
                                                        if let Some(subscribe_request) =
                                                            pending_subscriptions.remove(&id)
                                                        {
                                                            subscriptions.insert(
                                                                id.clone(),
                                                                subscribe_request,
                                                            );
                                                        }
                                                        let _ =
                                                            state.subscription_notifier.send(id);
                                                    }
                                                }

                                                // Unsubscribing confirmation
                                                Ok(WsResponse::Unsubscribe(unsubscribe)) => {
                                                    connection_had_activity = true;
                                                    let mut subscriptions =
                                                        state.subscriptions.lock().await;
                                                    for id in unsubscribe.args {
                                                        subscriptions.remove(&id);
                                                    }
                                                }

                                                // Status update(s)
                                                Ok(WsResponse::Update(update)) => {
                                                    connection_had_activity = true;
                                                    for update in update.args {
                                                        if let Err(e) =
                                                            state.update_notifier.send(update)
                                                        {
                                                            warn!("Failed to broadcast update: {e}");
                                                        }
                                                    }
                                                }

                                                // Invoice request(s)
                                                Ok(WsResponse::InvoiceRequest(invoice_request)) => {
                                                    connection_had_activity = true;
                                                    for invoice_request in invoice_request.args {
                                                        if let Err(e) = state
                                                            .invoice_request_notifier
                                                            .send(invoice_request)
                                                        {
                                                            warn!(
                                                                "Failed to broadcast invoice request: {e}"
                                                            );
                                                        }
                                                    }
                                                }

                                                // Error response
                                                Ok(WsResponse::Error(error)) => {
                                                    connection_had_activity = true;
                                                    if let Err(e) =
                                                        state.error_notifier.send(error)
                                                    {
                                                        warn!("Failed to broadcast error: {e}");
                                                    }
                                                }

                                                // A response to one of our pings
                                                Ok(WsResponse::Pong) => {
                                                    connection_had_activity = true;
                                                    debug!("Received pong");
                                                }

                                                // Either an invalid response, or an error related to subscription
                                                Err(e) => error!(
                                                    "Failed to parse websocket response: {e:?} - response: {payload}"
                                                ),
                                            }
                                        },
                                        Ok(msg) => warn!("Unhandled msg: {msg:?}"),
                                        Err(e) => {
                                            error!("Received stream error: {e:?}");
                                            let _ = connection.ws.close().await;
                                            break;
                                        }
                                    },
                                    None => {
                                        warn!("Received nothing from the stream");
                                        let _ = connection.ws.close().await;
                                        break;
                                    },
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Error connecting to websocket: {e:?}");
                }
            }

            state.connected.store(false, Ordering::SeqCst);
            if connection_had_activity {
                reconnect_attempt = 0;
            }
            let base = config.reconnect_delay.max(MIN_RECONNECT_DELAY);
            let delay = reconnect_backoff(
                config.reconnect_delay,
                reconnect_attempt,
                reconnect_jitter(base),
            );
            reconnect_attempt = reconnect_attempt.saturating_add(1);
            debug!("Reconnecting websocket in {delay:?}");
            tokio::select! {
                _ = sleep(delay) => {},
                _ = shutdown_receiver.changed() => break 'outer,
            }
        }

        state.connected.store(false, Ordering::SeqCst);
    }
}

impl Drop for BoltzWsApi {
    fn drop(&mut self) {
        self.state.shutdown_sender.send_replace(true);
    }
}

#[cfg(test)]
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod shutdown_tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bitcoin::base64::Engine;
    use bitcoin::hashes::{sha1, Hash};

    use super::{
        reconnect_backoff, BoltzWsApi, BoltzWsConfig, MAX_RECONNECT_DELAY, MIN_RECONNECT_DELAY,
    };

    fn config(reconnect_delay: Duration) -> BoltzWsConfig {
        BoltzWsConfig {
            reconnect_delay,
            ..BoltzWsConfig::default()
        }
    }

    fn accept_websocket(listener: &TcpListener) -> TcpStream {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buf = [0_u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let read = stream.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..read]);
        }
        let key = String::from_utf8_lossy(&request)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_string())
            })
            .unwrap();
        let accept = bitcoin::base64::engine::general_purpose::STANDARD.encode(
            sha1::Hash::hash(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes())
                .to_byte_array(),
        );
        write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .unwrap();
        stream
    }

    #[test]
    fn reconnect_backoff_has_floor_growth_and_cap() {
        assert_eq!(
            reconnect_backoff(Duration::ZERO, 0, Duration::ZERO),
            MIN_RECONNECT_DELAY
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(2), 0, Duration::ZERO),
            Duration::from_secs(2)
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(2), 1, Duration::ZERO),
            Duration::from_secs(4)
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(2), 31, Duration::ZERO),
            MAX_RECONNECT_DELAY
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(2), 0, Duration::from_secs(2)),
            Duration::from_secs(4)
        );
        assert_eq!(
            reconnect_backoff(Duration::from_secs(2), 31, Duration::from_secs(2)),
            MAX_RECONNECT_DELAY
        );
    }

    /// Runs the loop and expects `shutdown` to end it promptly.
    async fn shuts_down(api: Arc<BoltzWsApi>, before: impl std::future::Future<Output = ()>) {
        let running = tokio::spawn(api.clone().run_ws_loop());
        before.await;
        api.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("run_ws_loop did not return after shutdown")
            .unwrap();
        assert!(!api.is_connected().await);
    }

    #[tokio::test]
    async fn shutdown_ends_a_loop_that_is_waiting_to_reconnect() {
        // Nothing listens on port 1: the loop dials, fails and backs off for
        // longer than the test waits.
        let api = Arc::new(BoltzWsApi::new(
            "ws://127.0.0.1:1/v2/ws".to_string(),
            config(Duration::from_secs(600)),
        ));
        shuts_down(api, tokio::time::sleep(Duration::from_millis(200))).await;
    }

    #[tokio::test]
    async fn shutdown_closes_a_connected_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v2/ws", listener.local_addr().unwrap());
        // A one-connection WebSocket server that reports the first frame's
        // opcode it receives from the client, or `None` at EOF.
        let server = std::thread::spawn(move || {
            let mut stream = accept_websocket(&listener);
            let mut header = [0u8; 2];
            match stream.read(&mut header) {
                Ok(2) => Some(header[0] & 0x0f),
                _ => None,
            }
        });

        let api = Arc::new(BoltzWsApi::new(url, config(Duration::from_secs(600))));
        let connected = {
            let api = api.clone();
            async move {
                for _ in 0..100 {
                    if api.is_connected().await {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("never connected");
            }
        };
        shuts_down(api, connected).await;
        // 0x8: the client sent a close frame rather than vanishing.
        assert_eq!(server.join().unwrap(), Some(0x8));
    }

    #[tokio::test]
    async fn close_frames_respect_reconnect_delay() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v2/ws", listener.local_addr().unwrap());
        let reconnect_delay = Duration::from_millis(500);
        let (attempts_sender, attempts_receiver) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            let mut attempts = Vec::new();
            for _ in 0..2 {
                let mut stream = accept_websocket(&listener);
                attempts.push(Instant::now());
                stream.write_all(&[0x88, 0x00]).unwrap();
            }
            attempts_sender.send(attempts).unwrap();
        });

        let api = Arc::new(BoltzWsApi::new(url, config(reconnect_delay)));
        let running = tokio::spawn(api.clone().run_ws_loop());
        let attempts = tokio::time::timeout(Duration::from_secs(5), attempts_receiver)
            .await
            .expect("second connection was not attempted")
            .unwrap();
        api.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("run_ws_loop did not return after shutdown")
            .unwrap();
        server.join().unwrap();

        assert!(attempts[1].duration_since(attempts[0]) >= reconnect_delay);
    }

    #[tokio::test]
    async fn dropping_last_handle_stops_loop() {
        let api = Arc::new(BoltzWsApi::new(
            "ws://127.0.0.1:1/v2/ws".to_string(),
            config(Duration::from_secs(600)),
        ));
        let weak = Arc::downgrade(&api);
        let running = tokio::spawn(api.clone().run_ws_loop());

        drop(api);
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("run_ws_loop retained the last handle")
            .unwrap();
        assert!(weak.upgrade().is_none());
    }
}

#[cfg(test)]
#[cfg(feature = "regtest")]
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod tests {
    use std::sync::Arc;

    use crate::boltz::{
        BoltzApiClientV2, BoltzWsConfig, CreateBolt12OfferRequest, GetBolt12FetchRequest,
        BOLTZ_REGTEST,
    };
    use crate::util::setup_logger;
    use serial_test::serial;
    use tokio::sync::oneshot;

    #[macros::async_test_all]
    #[serial]
    async fn test_subscribe_swap() {
        setup_logger();

        let boltz_api_v2 = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
        let ws = Arc::new(boltz_api_v2.ws(BoltzWsConfig::default()));

        assert!(!ws.is_connected().await);
        tokio::spawn(ws.clone().run_ws_loop());

        let swap_id = "swap_id";
        ws.subscribe_swap(swap_id).await.unwrap();
        assert!(ws.is_connected().await);
        assert!(ws.is_tracking(swap_id).await);
        let swap_ids = ws.swap_ids().await;
        assert!(swap_ids.contains(swap_id));

        ws.reconnect().await.unwrap();
        // we should resubscribe to the swap internally
        let mut subs = ws.state.subscription_notifier.subscribe();
        assert_eq!(subs.recv().await.unwrap(), swap_id);
    }

    #[macros::async_test_all]
    #[serial]
    async fn test_subscribe_invoice_request() {
        setup_logger();

        let offer = "lno1qgsqvgnwgcg35z6ee2h3yczraddm72xrfua9uve2rlrm9deu7xyfzrcsjgpnk92d4djxzuvgt65hwfn94vm2dfxa5c8pc9zyhgqz6rzfzmk40jsrqwkt9ar7t0q285ag5e3ksng3r0dt32gqm5tuwc4m0ks8pfu6q5nszqm2hw2ruqxzq0hp6r9va4weev8qwm3hq4nmahcshkjaqdzezudyq5qzerxh2gwyna5ge6alhucq80ulhpjkh5aeglz37yekzrc5j0gjfru4e7u9aerf8r6sjwknef73vggr5ye6r8mn2a276g9u48ctjy0p8xm2qnyz6ghmdjux27qkh7t7mres";
        let signature = "0f86a6bc7bc34baeaf6f8a5539af3e20bbd5413e33ee9c214d9cd1821887a810639496bbdbefb2fe7fb1dd094c114ec2d038a9dd925b58683b57b83fa488c2f7";

        let boltz_api_v2 = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
        let ws = Arc::new(boltz_api_v2.ws(BoltzWsConfig::default()));

        assert!(!ws.is_connected().await);
        tokio::spawn(ws.clone().run_ws_loop());

        ws.subscribe_offer(offer, signature).await.unwrap();
        assert!(ws.is_connected().await);
        assert!(ws.is_tracking(offer).await);

        ws.reconnect().await.unwrap();
        // we should resubscribe to the offer internally
        let mut subs = ws.state.subscription_notifier.subscribe();
        assert_eq!(subs.recv().await.unwrap(), offer);
    }

    #[macros::async_test_all]
    #[serial]
    async fn test_receive_invoice_request_error_response() {
        setup_logger();

        let offer = "lno1qgsqvgnwgcg35z6ee2h3yczraddm72xrfua9uve2rlrm9deu7xyfzrcsjgpnk92d4djxzuvgt65hwfn94vm2dfxa5c8pc9zyhgqz6rzfzmk40jsrqwkt9ar7t0q285ag5e3ksng3r0dt32gqm5tuwc4m0ks8pfu6q5nszqm2hw2ruqxzq0hp6r9va4weev8qwm3hq4nmahcshkjaqdzezudyq5qzerxh2gwyna5ge6alhucq80ulhpjkh5aeglz37yekzrc5j0gjfru4e7u9aerf8r6sjwknef73vggr5ye6r8mn2a276g9u48ctjy0p8xm2qnyz6ghmdjux27qkh7t7mres";
        let signature = "0f86a6bc7bc34baeaf6f8a5539af3e20bbd5413e33ee9c214d9cd1821887a810639496bbdbefb2fe7fb1dd094c114ec2d038a9dd925b58683b57b83fa488c2f7";

        let boltz_api_v2 = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
        let ws = Arc::new(boltz_api_v2.ws(BoltzWsConfig::default()));

        // Register the offer with the server
        let register_offer_result = boltz_api_v2
            .post_bolt12_offer(CreateBolt12OfferRequest {
                offer: offer.to_string(),
                url: None,
            })
            .await;
        if let Err(err) = register_offer_result {
            // Regtest backend keeps state across runs; tolerate re-registering
            // the same static offer used by this test fixture.
            assert!(
                err.to_string().contains("registered already"),
                "unexpected offer registration error: {err}"
            );
        }

        assert!(!ws.is_connected().await);
        tokio::spawn(ws.clone().run_ws_loop());

        ws.subscribe_offer(offer, signature).await.unwrap();
        assert!(ws.is_connected().await);
        assert!(ws.is_tracking(offer).await);

        let mut rx = ws.invoice_requests();

        // Request a BOLT12 invoice in a separate task
        let boltz_api_v2_clone = boltz_api_v2.clone();
        let (complete_sender, complete_receiver) = oneshot::channel();
        tokio::spawn(async move {
            let res = boltz_api_v2_clone
                .get_bolt12_invoice(GetBolt12FetchRequest {
                    offer: offer.to_string(),
                    amount: 1000,
                    note: None,
                })
                .await;
            assert!(res.is_err());

            complete_sender.send(()).unwrap();
        });

        // Handle the WS message
        let req = rx.recv().await.unwrap();
        assert_eq!(req.offer, offer);

        let error = "Failed to create invoice";
        ws.send_invoice_error(&req.id, error).await.unwrap();

        complete_receiver.await.unwrap();
    }
}
