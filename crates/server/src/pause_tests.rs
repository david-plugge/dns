//! Pausing through the HTTP API changes how the DNS server answers.

use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use hickory_proto::{
    op::{Message, Query, ResponseCode},
    rr::{Name, RecordType},
};
use hickory_server::Server;
use tokio::net::UdpSocket;
use tower::ServiceExt;

use crate::{
    auth::{Authenticator, MasterPassword},
    blocking::{Blocker, BlockingConfig, Downloader},
    cache::{DnsCache, TtlBounds},
    dns::ForwardingHandler,
    http::{AppState, router},
    local_network::ClientNames,
    metrics::Metrics,
    query_store::{self, QueryReader, QueryWriter},
    upstream::UpstreamPool,
};

const PAUSE: &str = "/api/blocking/pause";

struct TestServer {
    app: Router,
    dns_address: SocketAddr,
    _dns: Server<ForwardingHandler>,
    _writer: QueryWriter,
}

impl TestServer {
    /// Blocks `blocked.example` and has no upstreams, so queries that are not blocked fail.
    async fn start() -> Self {
        let database = query_store::open(Path::new(":memory:"), "100MB").unwrap();
        let query_reader = Arc::new(QueryReader::new(database.try_clone().unwrap()));
        let (writer, query_recorder) = QueryWriter::spawn(database, Duration::from_secs(3600));
        let upstreams = Arc::new(UpstreamPool::new(Vec::new(), Duration::from_secs(1)));
        let blocker = Arc::new(Blocker::new(
            BlockingConfig {
                blocklists: Vec::new(),
                allowlists: Vec::new(),
                blocked_domains: vec![Box::from("blocked.example")],
                allowed_domains: Vec::new(),
                cache_dir: std::env::temp_dir(),
                refresh_interval: Duration::from_secs(86_400),
            },
            Downloader::new(upstreams.clone()).unwrap(),
        ));
        blocker.load().await;
        let metrics = Arc::new(Metrics::new());
        let ttl_bounds = TtlBounds::new(
            Duration::ZERO,
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .unwrap();

        let mut dns = Server::new(ForwardingHandler::new(
            upstreams.clone(),
            None,
            DnsCache::new(10, ttl_bounds),
            blocker.clone(),
            Duration::from_secs(10),
            query_recorder.clone(),
            metrics.clone(),
        ));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dns_address = socket.local_addr().unwrap();
        dns.register_socket(socket);

        let app = router(
            AppState {
                auth: Arc::new(Authenticator::new(
                    MasterPassword::Plain(Box::from("secret")),
                    Duration::from_secs(3600),
                )),
                query_reader,
                client_names: Arc::new(ClientNames::new(None)),
                upstreams,
                blocker,
                metrics,
                query_recorder,
            },
            Path::new("unused"),
        );
        Self {
            app,
            dns_address,
            _dns: dns,
            _writer: writer,
        }
    }

    async fn login(&self) -> String {
        let request = Request::post("/api/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"password":"secret"}"#))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned()
    }

    async fn pause(&self, cookie: &str, body: &'static str) -> StatusCode {
        let request = Request::post(PAUSE)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap().status()
    }

    async fn resume(&self, cookie: &str) -> StatusCode {
        let request = Request::delete(PAUSE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap().status()
    }

    /// Asks from 127.0.0.1.
    async fn is_blocked(&self) -> bool {
        let mut query = Message::query();
        query.add_query(Query::query(
            Name::from_ascii("blocked.example.").unwrap(),
            RecordType::A,
        ));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket
            .send_to(&query.to_vec().unwrap(), self.dns_address)
            .await
            .unwrap();
        let mut buffer = [0; 1232];
        let length = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buffer))
            .await
            .expect("no DNS response")
            .unwrap();
        let response = Message::from_vec(&buffer[..length]).unwrap();
        match response.metadata.response_code {
            ResponseCode::NoError => true,
            ResponseCode::ServFail => false,
            other => panic!("unexpected response {other}"),
        }
    }
}

#[tokio::test]
async fn pausing_all_devices_lifts_blocking_until_resumed() {
    let server = TestServer::start().await;
    let cookie = server.login().await;
    assert!(server.is_blocked().await);

    let status = server
        .pause(
            &cookie,
            r#"{"duration_seconds":60,"target":{"scope":"all"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!server.is_blocked().await);

    assert_eq!(server.resume(&cookie).await, StatusCode::NO_CONTENT);
    assert!(server.is_blocked().await);
}

#[tokio::test]
async fn pausing_selected_devices_keeps_blocking_the_others() {
    let server = TestServer::start().await;
    let cookie = server.login().await;

    server
        .pause(
            &cookie,
            r#"{"duration_seconds":60,"target":{"scope":"clients","clients":["10.0.0.9"]}}"#,
        )
        .await;
    assert!(server.is_blocked().await);

    server
        .pause(
            &cookie,
            r#"{"duration_seconds":60,"target":{"scope":"clients","clients":["127.0.0.1"]}}"#,
        )
        .await;
    assert!(!server.is_blocked().await);
}

#[tokio::test]
async fn invalid_and_unauthenticated_pauses_are_rejected() {
    let server = TestServer::start().await;
    let cookie = server.login().await;
    let too_short = r#"{"duration_seconds":59,"target":{"scope":"all"}}"#;
    let valid = r#"{"duration_seconds":60,"target":{"scope":"all"}}"#;

    assert_eq!(
        server.pause(&cookie, too_short).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(server.pause("", valid).await, StatusCode::UNAUTHORIZED);
    assert_eq!(server.resume("").await, StatusCode::UNAUTHORIZED);
    assert!(server.is_blocked().await);
}
