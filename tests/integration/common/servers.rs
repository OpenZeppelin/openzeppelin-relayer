//! In-process HTTP servers the relayer talks to during a scenario: a JSON-RPC
//! proxy that injects faults in front of Anvil, and a webhook receiver.

use actix_web::{web, App, HttpRequest, HttpResponse, HttpServer};
use serde_json::Value;
use std::{
    env,
    net::TcpListener,
    sync::{mpsc, Arc, Mutex},
    thread::JoinHandle,
};

/// Host under which the relayer reaches the test process. Differs from loopback
/// when the relayer runs in a container.
fn callback_host() -> String {
    env::var("E2E_CALLBACK_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// An actix server on its own thread, stopped on drop.
struct BackgroundServer {
    url: String,
    handle: actix_web::dev::ServerHandle,
    thread: Option<JoinHandle<()>>,
}

impl BackgroundServer {
    fn start(configure: impl Fn(&mut web::ServiceConfig) + Clone + Send + 'static) -> Self {
        let host = callback_host();
        // Only leave loopback when a container has to reach us.
        let bind = if host == "127.0.0.1" {
            "127.0.0.1:0"
        } else {
            "0.0.0.0:0"
        };
        let listener = TcpListener::bind(bind).expect("bind test server");
        let port = listener.local_addr().expect("local address").port();
        let (sender, receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            actix_web::rt::System::new().block_on(async move {
                let server = HttpServer::new(move || App::new().configure(configure.clone()))
                    .workers(1)
                    .disable_signals()
                    .shutdown_timeout(1)
                    .listen(listener)
                    .expect("listen")
                    .run();
                sender.send(server.handle()).expect("report handle");
                server.await.expect("test server");
            });
        });
        Self {
            url: format!("http://{host}:{port}"),
            handle: receiver.recv().expect("test server started"),
            thread: Some(thread),
        }
    }
}

impl Drop for BackgroundServer {
    fn drop(&mut self) {
        // `stop` sends the command immediately; the future only waits for it.
        drop(self.handle.stop(false));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the proxy does with JSON-RPC requests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fault {
    /// Pass everything through.
    None,
    /// Answer every request with HTTP 500 without forwarding it.
    Unavailable,
    /// Forward broadcasts but answer HTTP 500, as when a node accepts a
    /// transaction and the connection dies before its reply arrives.
    LoseBroadcastReply,
}

struct ProxyState {
    upstream: String,
    http: reqwest::Client,
    fault: Mutex<Fault>,
    methods: Mutex<Vec<String>>,
}

/// JSON-RPC proxy in front of Anvil with switchable faults.
pub struct FaultProxy {
    server: BackgroundServer,
    state: Arc<ProxyState>,
}

impl FaultProxy {
    pub fn start(upstream: &str) -> Self {
        let state = Arc::new(ProxyState {
            upstream: upstream.to_string(),
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("HTTP client"),
            fault: Mutex::new(Fault::None),
            methods: Mutex::new(Vec::new()),
        });
        let shared = web::Data::from(state.clone());
        let server = BackgroundServer::start(move |config| {
            config
                .app_data(shared.clone())
                .default_service(web::to(forward));
        });
        Self { server, state }
    }

    pub fn url(&self) -> String {
        self.server.url.clone()
    }

    pub fn set_fault(&self, fault: Fault) {
        *self.state.fault.lock().unwrap() = fault;
    }

    /// How many requests for `method` reached the proxy, failed ones included.
    pub fn requests(&self, method: &str) -> usize {
        let methods = self.state.methods.lock().unwrap();
        methods.iter().filter(|m| *m == method).count()
    }
}

async fn forward(state: web::Data<ProxyState>, body: web::Bytes) -> HttpResponse {
    let method = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|request| request["method"].as_str().map(str::to_string))
        .unwrap_or_default();
    state.methods.lock().unwrap().push(method.clone());

    let fault = *state.fault.lock().unwrap();
    if fault == Fault::Unavailable {
        return HttpResponse::InternalServerError().body("injected fault");
    }

    let reply = async {
        state
            .http
            .post(&state.upstream)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await?
            .bytes()
            .await
    }
    .await;

    if fault == Fault::LoseBroadcastReply && method == "eth_sendRawTransaction" {
        return HttpResponse::InternalServerError().body("injected fault");
    }
    match reply {
        Ok(reply) => HttpResponse::Ok()
            .content_type("application/json")
            .body(reply),
        Err(error) => HttpResponse::BadGateway().body(error.to_string()),
    }
}

/// One webhook call as received: exact bytes, so signatures can be verified.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub signature: Option<String>,
    pub body: Vec<u8>,
}

impl Delivery {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("webhook body is JSON")
    }
}

/// Webhook endpoint that records every call.
pub struct WebhookReceiver {
    server: BackgroundServer,
    deliveries: Arc<Mutex<Vec<Delivery>>>,
}

impl WebhookReceiver {
    pub fn start() -> Self {
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let shared = web::Data::from(deliveries.clone());
        let server = BackgroundServer::start(move |config| {
            config
                .app_data(shared.clone())
                .default_service(web::to(record));
        });
        Self { server, deliveries }
    }

    pub fn url(&self) -> String {
        format!("{}/webhook", self.server.url)
    }

    pub fn deliveries(&self) -> Vec<Delivery> {
        self.deliveries.lock().unwrap().clone()
    }
}

async fn record(
    deliveries: web::Data<Mutex<Vec<Delivery>>>,
    request: HttpRequest,
    body: web::Bytes,
) -> HttpResponse {
    let signature = request
        .headers()
        .get("X-Signature")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    deliveries.lock().unwrap().push(Delivery {
        signature,
        body: body.to_vec(),
    });
    HttpResponse::Ok().finish()
}
