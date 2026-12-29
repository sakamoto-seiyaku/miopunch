//! Integration tests for on-demand local loopback HTTP/WebSocket Web proxy (`NativeWebProxy`).
use crate::common::{grant_member_service, spawn_local_relay_config};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http::{HeaderValue, Request, Response, StatusCode, header};
use http_body_util::{
    BodyExt as _, Empty, Full, StreamBody, combinators::UnsyncBoxBody,
};
use hyper::{
    body::{Frame, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use miocube_native::{
    manual_admission::AdmissionStage,
    native_client::{ClientError, NativeClient},
    service_policy, web,
};
use std::{
    convert::Infallible,
    io,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
};
use tokio_websockets::{CloseCode, Message, ServerBuilder};

type TestBody = UnsyncBoxBody<Bytes, io::Error>;

const STATIC_HTML: &[u8] = b"<h1>MioCube Web Proxy OK</h1>";
const LARGE_CHUNKS: usize = 16;
const LARGE_CHUNK_LEN: usize = 16 * 1024; // 256 KiB total

fn large_payload_bytes() -> Vec<u8> {
    let mut out = Vec::with_capacity(LARGE_CHUNKS * LARGE_CHUNK_LEN);
    for chunk_idx in 0..LARGE_CHUNKS {
        let byte = (chunk_idx as u8).wrapping_mul(17).wrapping_add(0x21);
        out.extend(std::iter::repeat_n(byte, LARGE_CHUNK_LEN));
    }
    out
}

fn proxy_http_client() -> reqwest::Client {
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_sslkeylogfile(false)
        .tls_backend_preconfigured(tls)
        .build()
        .unwrap()
}

struct UpstreamServer {
    origin: String,
    seen_ws_cookie: Arc<Mutex<Option<String>>>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl UpstreamServer {
    async fn start() -> Result<Self, ClientError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let origin = format!("http://{addr}");
        let seen_ws_cookie = Arc::new(Mutex::new(None));
        let (stop, mut stopped) = watch::channel(false);

        let origin_bg = origin.clone();
        let ws_cookie_bg = Arc::clone(&seen_ws_cookie);
        let task = tokio::spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let origin_conn = origin_bg.clone();
                        let ws_cookie_conn = Arc::clone(&ws_cookie_bg);
                        let mut stop_conn = stopped.clone();
                        conns.spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let origin_req = origin_conn.clone();
                                let ws_cookie_req = Arc::clone(&ws_cookie_conn);
                                async move {
                                    Ok::<Response<TestBody>, Infallible>(
                                        handle_upstream(req, origin_req, ws_cookie_req).await,
                                    )
                                }
                            });
                            let conn = http1::Builder::new()
                                .serve_connection(io, svc)
                                .with_upgrades();
                            tokio::select! {
                                _ = stop_conn.changed() => {}
                                _ = conn => {}
                            }
                        });
                    }
                    _ = conns.join_next(), if !conns.is_empty() => {}
                }
            }
            conns.abort_all();
            while conns.join_next().await.is_some() {}
        });

        Ok(Self {
            origin,
            seen_ws_cookie,
            stop,
            task,
        })
    }

    async fn close(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn full_body(bytes: impl Into<Bytes>) -> TestBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn empty_body() -> TestBody {
    Empty::new()
        .map_err(|never| match never {})
        .boxed_unsync()
}

async fn handle_upstream(
    req: Request<Incoming>,
    origin: String,
    seen_ws_cookie: Arc<Mutex<Option<String>>>,
) -> Response<TestBody> {
    let cookie_str = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();

    match req.uri().path() {
        "/index.html" => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header("x-seen-cookie", HeaderValue::from_str(&cookie_str).unwrap())
            .body(full_body(STATIC_HTML))
            .unwrap(),
        "/upload" => {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            Response::builder()
                .status(StatusCode::OK)
                .body(full_body(format!("len={}", body.len())))
                .unwrap()
        }
        "/redirect" => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, format!("{origin}/after-redirect?ok=1"))
            .header(
                header::SET_COOKIE,
                "upstream_sid=xyz123; Domain=127.0.0.1; Path=/; HttpOnly; Secure",
            )
            .body(empty_body())
            .unwrap(),
        "/after-redirect" => Response::builder()
            .status(StatusCode::OK)
            .body(full_body(
                format!("redirected:{}", req.uri().query().unwrap_or("")),
            ))
            .unwrap(),
        "/large" => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, io::Error>>(4);
            tokio::spawn(async move {
                for chunk_idx in 0..LARGE_CHUNKS {
                    let byte = (chunk_idx as u8).wrapping_mul(17).wrapping_add(0x21);
                    let chunk = vec![byte; LARGE_CHUNK_LEN];
                    if tx.send(Ok(Frame::data(Bytes::from(chunk)))).await.is_err() {
                        break;
                    }
                }
            });
            let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(StreamBody::new(stream).boxed_unsync())
                .unwrap()
        }
        "/ws" => {
            *seen_ws_cookie.lock().unwrap() = Some(cookie_str);
            let Some(ws_key) = req
                .headers()
                .get(header::SEC_WEBSOCKET_KEY)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            else {
                return Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(empty_body())
                    .unwrap();
            };
            let mut combined = ws_key.into_bytes();
            combined.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &combined);
            let accept = STANDARD.encode(digest.as_ref());
            let on_upgrade = hyper::upgrade::on(req);
            tokio::spawn(async move {
                let Ok(upgraded) = on_upgrade.await else {
                    return;
                };
                let mut ws = ServerBuilder::new().serve(TokioIo::new(upgraded));
                while let Some(Ok(msg)) = ws.next().await {
                    if let Some(text) = msg.as_text() {
                        if ws.send(Message::text(text.to_owned())).await.is_err() {
                            break;
                        }
                    } else if msg.is_binary() {
                        if ws
                            .send(Message::binary(msg.as_payload().to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if let Some((code, reason)) = msg.as_close() {
                        let safe_code = if code.is_reserved() {
                            CloseCode::NORMAL_CLOSURE
                        } else {
                            code
                        };
                        let _ = ws.send(Message::close(Some(safe_code), reason)).await;
                        break;
                    }
                }
            });
            Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "Upgrade")
                .header(header::SEC_WEBSOCKET_ACCEPT, accept)
                .body(empty_body())
                .unwrap()
        }
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(full_body("not found"))
            .unwrap(),
    }
}

struct Pair {
    relay: Option<iroh_relay::server::Server>,
    provider: Option<NativeClient>,
    consumer: Option<NativeClient>,
}

impl Pair {
    async fn create(root: &Path) -> Result<Self, ClientError> {
        let (relay, _, config) = spawn_local_relay_config(true).await;
        let mut pair = Self {
            relay: Some(relay),
            provider: Some(
                NativeClient::create_with_resources(
                    root.join("provider"),
                    Ipv4Addr::LOCALHOST,
                    config.clone(),
                )
                .await?,
            ),
            consumer: None,
        };
        let result = async {
            let provider = pair.provider.as_ref().unwrap();
            provider
                .export_recovery_card_to(root.join("card"), Some("test-passphrase"))
                .await?;
            provider.acknowledge_recovery_saved().await?;
            let invitation = provider
                .issue_precode(service_policy::now() + 300, Some(1))
                .await?;
            pair.consumer = Some(
                NativeClient::join_with_resources(
                    root.join("consumer"),
                    &invitation,
                    Ipv4Addr::LOCALHOST,
                    config,
                )
                .await?,
            );
            if pair
                .consumer
                .as_ref()
                .unwrap()
                .request_admission(&invitation)
                .await?
                != AdmissionStage::Complete
            {
                return Err("admission incomplete".into());
            }
            provider
                .sync_services(pair.consumer.as_ref().unwrap().address())
                .await?;
            Ok::<_, ClientError>(())
        }
        .await;
        if let Err(primary) = result {
            let cleanup = pair.close().await;
            return Err(format!("pair primary={primary}; cleanup={cleanup:?}").into());
        }
        Ok(pair)
    }

    async fn close(&mut self) -> Result<(), ClientError> {
        let mut errors = Vec::new();
        if let Some(consumer) = self.consumer.take()
            && let Err(error) = consumer.close().await
        {
            errors.push(format!("consumer:{error}"));
        }
        if let Some(provider) = self.provider.take()
            && let Err(error) = provider.close().await
        {
            errors.push(format!("provider:{error}"));
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.shutdown().await;
        }
        if !errors.is_empty() {
            return Err(format!("cleanup:{errors:?}").into());
        }
        Ok(())
    }
}

fn proxy_origin_and_port(local_url: &str) -> (String, u16) {
    let parsed = url::Url::parse(local_url).expect("valid local proxy URL");
    let port = parsed.port().expect("ephemeral proxy port");
    (parsed.origin().ascii_serialization(), port)
}

async fn bootstrap_cookie(
    client: &reqwest::Client,
    local_url: &str,
) -> Result<(String, String), ClientError> {
    let resp = client.get(local_url).send().await?;
    if resp.status() != StatusCode::FOUND {
        return Err(format!("expected 302 bootstrap, got {}", resp.status()).into());
    }
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or("missing bootstrap Location")?
        .to_owned();
    let cache_control = resp
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !cache_control.eq_ignore_ascii_case("no-store") {
        return Err(format!("expected Cache-Control: no-store, got {cache_control}").into());
    }
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .ok_or("missing bootstrap Set-Cookie")?;
    if !set_cookie.contains("HttpOnly")
        || !set_cookie.contains("SameSite=Lax")
        || !set_cookie.contains("Path=/")
    {
        return Err(format!("incomplete Set-Cookie attributes: {set_cookie}").into());
    }
    let cookie_pair = set_cookie
        .split(';')
        .next()
        .ok_or("malformed Set-Cookie")?
        .trim()
        .to_owned();
    Ok((cookie_pair, location))
}

async fn wait_port_closed(port: u16) -> Result<(), ClientError> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| format!("proxy loopback port {port} stayed open").into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_proxy_auth_cookie_isolation_replay_and_body_limit() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = UpstreamServer::start().await.unwrap();
    let mut pair = Pair::create(temp.path()).await.unwrap();
    let http = proxy_http_client();

    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        grant_member_service(
            provider,
            service_policy::Service::Web,
            [consumer.status().await.node.node_id],
        )
        .await?;
        let (enabled, origins) = provider
            .configure_web_origins(vec![format!("{}/", upstream.origin)], vec![])
            .await?;
        assert!(enabled);
        assert_eq!(origins, vec![upstream.origin.clone()]);
        assert_eq!(provider.web_origins(), vec![upstream.origin.clone()]);
        provider.sync_services(consumer.address()).await?;

        let session = consumer
            .open_web_proxy(
                provider.address(),
                &format!("{}/index.html", upstream.origin),
            )
            .await?;
        assert_eq!(session.origin, upstream.origin);
        assert_eq!(session.peer, provider.address().id.to_string());

        let (proxy_origin, port) = proxy_origin_and_port(&session.local_url);

        // 1. Missing or wrong cookie returns 403 Forbidden.
        let unauth = http.get(format!("{proxy_origin}/index.html")).send().await?;
        assert_eq!(unauth.status(), StatusCode::FORBIDDEN);
        let wrong = http
            .get(format!("{proxy_origin}/index.html"))
            .header(header::COOKIE, format!("_miocube_proxy_{port}=deadbeef"))
            .send()
            .await?;
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
        let legacy_wrong = http
            .get(format!("{proxy_origin}/index.html"))
            .header(header::COOKIE, "_miocube_proxy=deadbeef")
            .send()
            .await?;
        assert_eq!(legacy_wrong.status(), StatusCode::FORBIDDEN);

        // 2. Open-redirect attempt on bootstrap endpoint is rejected without consuming token.
        let mut bad_next = url::Url::parse(&session.local_url)?;
        let token = bad_next
            .query_pairs()
            .find_map(|(k, v)| (k == "t").then(|| v.into_owned()))
            .ok_or("missing bootstrap token")?;
        bad_next
            .query_pairs_mut()
            .clear()
            .append_pair("t", &token)
            .append_pair("next", "//evil.example/steal");
        let bad_resp = http.get(bad_next.as_str()).send().await?;
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // 3. One-time /_miocube_auth exchanges token for port-scoped HttpOnly cookie + 302 redirect.
        let (cookie_pair, location) = bootstrap_cookie(&http, &session.local_url).await?;
        assert!(
            cookie_pair.starts_with(&format!("_miocube_proxy_{port}=")),
            "expected port-scoped cookie name, got {cookie_pair}"
        );
        assert_eq!(location, "/index.html");

        // 4. Replaying the same bootstrap URL returns 403 Forbidden (both without and with cookie).
        let replay_no_cookie = http.get(&session.local_url).send().await?;
        assert_eq!(replay_no_cookie.status(), StatusCode::FORBIDDEN);
        let replay_with_cookie = http
            .get(&session.local_url)
            .header(header::COOKIE, &cookie_pair)
            .send()
            .await?;
        assert_eq!(replay_with_cookie.status(), StatusCode::FORBIDDEN);

        // 5. Proxy strips _miocube_proxy before forwarding and preserves upstream business cookie.
        let ok_resp = http
            .get(format!("{proxy_origin}{location}"))
            .header(header::COOKIE, format!("{cookie_pair}; biz_session=hello42"))
            .send()
            .await?;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let seen_cookie = ok_resp
            .headers()
            .get("x-seen-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        assert_eq!(seen_cookie, "biz_session=hello42");
        assert!(!seen_cookie.contains("_miocube_proxy"));
        assert_eq!(ok_resp.bytes().await?.as_ref(), STATIC_HTML);

        // 6. Request body > MAX_REQUEST_BODY (1 MiB) returns 413 Payload Too Large.
        let oversized = http
            .post(format!("{proxy_origin}/upload"))
            .header(header::COOKIE, &cookie_pair)
            .body(vec![b'a'; web::MAX_REQUEST_BODY + 1])
            .send()
            .await?;
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

        assert!(consumer.close_web_proxy(&session.id).await);
        assert!(!consumer.close_web_proxy(&session.id).await);
        Ok::<_, ClientError>(())
    }
    .await;

    let cleanup = pair.close().await;
    upstream.close().await;
    assert!(
        result.is_ok() && cleanup.is_ok(),
        "primary={result:?}; cleanup={cleanup:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_proxy_http_streaming_redirect_rewrite_and_ws_echo() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = UpstreamServer::start().await.unwrap();
    let mut pair = Pair::create(temp.path()).await.unwrap();
    let http = proxy_http_client();

    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        grant_member_service(
            provider,
            service_policy::Service::Web,
            [consumer.status().await.node.node_id],
        )
        .await?;
        provider
            .configure_web_origins(vec![upstream.origin.clone()], vec![])
            .await?;
        provider.sync_services(consumer.address()).await?;

        let session = consumer
            .open_web_proxy(provider.address(), &format!("{}/", upstream.origin))
            .await?;
        let (proxy_origin, proxy_port) = proxy_origin_and_port(&session.local_url);
        let (cookie_pair, _) = bootstrap_cookie(&http, &session.local_url).await?;

        // 1. Same-origin 302 redirect Location rewritten locally & Set-Cookie Domain/Secure stripped.
        let redir = http
            .get(format!("{proxy_origin}/redirect"))
            .header(header::COOKIE, &cookie_pair)
            .send()
            .await?;
        assert_eq!(redir.status(), StatusCode::FOUND);
        let rewritten_loc = redir
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or("missing rewritten Location")?;
        assert_eq!(rewritten_loc, "/after-redirect?ok=1");
        assert!(!rewritten_loc.contains(&upstream.origin));
        let upstream_set_cookie = redir
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .ok_or("missing upstream Set-Cookie")?;
        assert!(upstream_set_cookie.contains("upstream_sid=xyz123"));
        assert!(!upstream_set_cookie.to_ascii_lowercase().contains("domain="));
        assert!(!upstream_set_cookie.to_ascii_lowercase().contains("secure"));

        // Follow the rewritten redirect through the proxy.
        let landed = http
            .get(format!("{proxy_origin}{rewritten_loc}"))
            .header(header::COOKIE, &cookie_pair)
            .send()
            .await?;
        assert_eq!(landed.status(), StatusCode::OK);
        assert_eq!(landed.text().await?, "redirected:ok=1");

        // 2. Large multi-chunk streaming HTTP response (256 KiB).
        let streamed = http
            .get(format!("{proxy_origin}/large"))
            .header(header::COOKIE, &cookie_pair)
            .send()
            .await?;
        assert_eq!(streamed.status(), StatusCode::OK);
        let bytes = streamed.bytes().await?;
        assert_eq!(bytes.as_ref(), large_payload_bytes().as_slice());

        // 3. Unauthenticated WebSocket upgrade must be rejected with 403.
        let ws_url = format!("ws://127.0.0.1:{proxy_port}/ws");
        assert!(
            tokio_websockets::ClientBuilder::new()
                .uri(&ws_url)?
                .connect()
                .await
                .is_err()
        );

        // 4. Authenticated WebSocket bidirectional text + binary echo + cookie stripping.
        let (mut ws, resp) = tokio_websockets::ClientBuilder::new()
            .uri(&ws_url)?
            .add_header(
                header::COOKIE,
                format!("{cookie_pair}; ws_biz=token99").parse()?,
            )?
            .connect()
            .await?;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

        ws.send(Message::text("hello-miocube-ws")).await?;
        let text_reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or("missing ws text echo")??;
        assert_eq!(text_reply.as_text(), Some("hello-miocube-ws"));

        let bin_payload: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        ws.send(Message::binary(bin_payload.clone())).await?;
        let bin_reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or("missing ws binary echo")??;
        assert!(bin_reply.is_binary());
        assert_eq!(&bin_reply.as_payload()[..], bin_payload.as_slice());

        let seen_ws = upstream.seen_ws_cookie.lock().unwrap().clone();
        assert_eq!(seen_ws.as_deref(), Some("ws_biz=token99"));

        ws.send(Message::close(Some(CloseCode::NORMAL_CLOSURE), "bye"))
            .await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;

        assert!(consumer.close_web_proxy(&session.id).await);
        wait_port_closed(proxy_port).await?;
        Ok::<_, ClientError>(())
    }
    .await;

    let cleanup = pair.close().await;
    upstream.close().await;
    assert!(
        result.is_ok() && cleanup.is_ok(),
        "primary={result:?}; cleanup={cleanup:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_proxy_tears_down_immediately_on_close_disable_and_acl_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = UpstreamServer::start().await.unwrap();
    let mut pair = Pair::create(temp.path()).await.unwrap();
    let http = proxy_http_client();

    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        let consumer_id = consumer.status().await.node.node_id;
        let web_acl_rev =
            grant_member_service(provider, service_policy::Service::Web, [consumer_id]).await?;
        provider
            .configure_web_origins(vec![upstream.origin.clone()], vec![])
            .await?;
        provider.sync_services(consumer.address()).await?;

        // Case A: explicit close_web_proxy disconnects active WS and releases loopback port.
        let s1 = consumer
            .open_web_proxy(provider.address(), &format!("{}/index.html", upstream.origin))
            .await?;
        let (_, port1) = proxy_origin_and_port(&s1.local_url);
        let (cookie1, _) = bootstrap_cookie(&http, &s1.local_url).await?;
        let (mut ws1, _) = tokio_websockets::ClientBuilder::new()
            .uri(&format!("ws://127.0.0.1:{port1}/ws"))?
            .add_header(header::COOKIE, cookie1.parse()?)?
            .connect()
            .await?;
        assert!(consumer.close_web_proxy(&s1.id).await);
        wait_port_closed(port1).await?;
        let ws1_end = tokio::time::timeout(Duration::from_secs(5), ws1.next()).await?;
        assert!(
            matches!(ws1_end, None | Some(Err(_)))
                || ws1_end
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|m| m.is_close()),
            "expected active WS to close after close_web_proxy, got {ws1_end:?}"
        );

        // Case B: provider disables Web service -> active WS disconnects and proxy port is released.
        let s2 = consumer
            .open_web_proxy(provider.address(), &format!("{}/index.html", upstream.origin))
            .await?;
        let (_, port2) = proxy_origin_and_port(&s2.local_url);
        let (cookie2, _) = bootstrap_cookie(&http, &s2.local_url).await?;
        let (mut ws2, _) = tokio_websockets::ClientBuilder::new()
            .uri(&format!("ws://127.0.0.1:{port2}/ws"))?
            .add_header(header::COOKIE, cookie2.parse()?)?
            .connect()
            .await?;
        let (enabled, origins) = provider.configure_web_origins(vec![], vec![]).await?;
        assert!(!enabled);
        assert!(origins.is_empty());
        assert!(provider.web_origins().is_empty());
        provider.sync_services(consumer.address()).await?;
        wait_port_closed(port2).await?;
        let ws2_end = tokio::time::timeout(Duration::from_secs(5), ws2.next()).await?;
        assert!(
            matches!(ws2_end, None | Some(Err(_)))
                || ws2_end
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|m| m.is_close()),
            "expected active WS to close after provider disable_web, got {ws2_end:?}"
        );

        // Case C: provider revokes Web ACL -> proxy tears down and releases loopback port.
        provider
            .configure_web_origins(vec![upstream.origin.clone()], vec![])
            .await?;
        provider.sync_services(consumer.address()).await?;
        let s3 = consumer
            .open_web_proxy(provider.address(), &format!("{}/index.html", upstream.origin))
            .await?;
        let (origin3, port3) = proxy_origin_and_port(&s3.local_url);
        let (cookie3, _) = bootstrap_cookie(&http, &s3.local_url).await?;
        let ok = http
            .get(format!("{origin3}/index.html"))
            .header(header::COOKIE, &cookie3)
            .send()
            .await?;
        assert_eq!(ok.status(), StatusCode::OK);

        provider
            .set_service_rule(
                provider.status().await.node.node_id,
                service_policy::Service::Web,
                Some(web_acl_rev),
                service_policy::ServiceRule::default(),
            )
            .await?;
        provider.sync_services(consumer.address()).await?;
        wait_port_closed(port3).await?;

        Ok::<_, ClientError>(())
    }
    .await;

    let cleanup = pair.close().await;
    upstream.close().await;
    assert!(
        result.is_ok() && cleanup.is_ok(),
        "primary={result:?}; cleanup={cleanup:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_proxy_concurrent_sessions_and_origin_csrf_protection() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = UpstreamServer::start().await.unwrap();
    let mut pair = Pair::create(temp.path()).await.unwrap();
    let http = proxy_http_client();

    let result = async {
        let provider = pair.provider.as_ref().unwrap();
        let consumer = pair.consumer.as_ref().unwrap();
        grant_member_service(
            provider,
            service_policy::Service::Web,
            [consumer.status().await.node.node_id],
        )
        .await?;
        provider
            .configure_web_origins(vec![upstream.origin.clone()], vec![])
            .await?;
        provider.sync_services(consumer.address()).await?;

        // (a) Two concurrent proxy sessions use distinct port-scoped cookies, do not collide
        // in a shared browser cookie jar, and strip sibling _miocube_proxy_* cookies upstream.
        let s1 = consumer
            .open_web_proxy(
                provider.address(),
                &format!("{}/index.html", upstream.origin),
            )
            .await?;
        let s2 = consumer
            .open_web_proxy(
                provider.address(),
                &format!("{}/index.html", upstream.origin),
            )
            .await?;
        let (origin1, port1) = proxy_origin_and_port(&s1.local_url);
        let (origin2, port2) = proxy_origin_and_port(&s2.local_url);
        assert_ne!(port1, port2);

        let (cookie1, _) = bootstrap_cookie(&http, &s1.local_url).await?;
        let (cookie2, _) = bootstrap_cookie(&http, &s2.local_url).await?;
        assert!(cookie1.starts_with(&format!("_miocube_proxy_{port1}=")));
        assert!(cookie2.starts_with(&format!("_miocube_proxy_{port2}=")));

        let shared_jar = format!("{cookie1}; {cookie2}; _miocube_proxy_9999=other; biz=shared");
        for origin in [&origin1, &origin2] {
            let resp = http
                .get(format!("{origin}/index.html"))
                .header(header::COOKIE, &shared_jar)
                .send()
                .await?;
            assert_eq!(resp.status(), StatusCode::OK);
            let seen_cookie = resp
                .headers()
                .get("x-seen-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(seen_cookie, "biz=shared");
            assert!(!seen_cookie.contains("_miocube_proxy"));
        }

        // Session 2's cookie alone cannot authenticate session 1.
        let cross_cookie = http
            .get(format!("{origin1}/index.html"))
            .header(header::COOKIE, &cookie2)
            .send()
            .await?;
        assert_eq!(cross_cookie.status(), StatusCode::FORBIDDEN);

        // (b) Cross-port Origin and Origin: null are rejected with 403 on HTTP POST & WS upgrade,
        // while matching Origin: http://127.0.0.1:{local_port} succeeds.
        for bad_origin in ["http://127.0.0.1:9999", "null"] {
            let post_reject = http
                .post(format!("{origin1}/upload"))
                .header(header::COOKIE, &cookie1)
                .header(header::ORIGIN, bad_origin)
                .body("csrf-payload")
                .send()
                .await?;
            assert_eq!(post_reject.status(), StatusCode::FORBIDDEN);

            let ws_http_reject = http
                .get(format!("{origin1}/ws"))
                .header(header::COOKIE, &cookie1)
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .header(header::ORIGIN, bad_origin)
                .send()
                .await?;
            assert_eq!(ws_http_reject.status(), StatusCode::FORBIDDEN);

            let ws_client_reject = tokio_websockets::ClientBuilder::new()
                .uri(&format!("ws://127.0.0.1:{port1}/ws"))?
                .add_header(header::COOKIE, cookie1.parse()?)?
                .add_header(header::ORIGIN, bad_origin.parse()?)?
                .connect()
                .await;
            assert!(
                ws_client_reject.is_err(),
                "expected WebSocket upgrade with Origin={bad_origin} to fail"
            );
        }

        // Cross-site Sec-Fetch-Site on non-GET/HEAD is rejected with 403.
        let cross_site_post = http
            .post(format!("{origin1}/upload"))
            .header(header::COOKIE, &cookie1)
            .header("sec-fetch-site", "cross-site")
            .body("csrf-payload")
            .send()
            .await?;
        assert_eq!(cross_site_post.status(), StatusCode::FORBIDDEN);

        // Matching loopback Origin succeeds on both HTTP POST and WebSocket upgrade.
        let post_ok = http
            .post(format!("{origin1}/upload"))
            .header(header::COOKIE, &cookie1)
            .header(header::ORIGIN, &origin1)
            .body("ok")
            .send()
            .await?;
        assert_eq!(post_ok.status(), StatusCode::OK);
        assert_eq!(post_ok.text().await?, "len=2");

        let (mut ws, ws_resp) = tokio_websockets::ClientBuilder::new()
            .uri(&format!("ws://127.0.0.1:{port1}/ws"))?
            .add_header(header::COOKIE, cookie1.parse()?)?
            .add_header(header::ORIGIN, origin1.parse()?)?
            .connect()
            .await?;
        assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        ws.send(Message::text("same-origin-ws")).await?;
        let ws_reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or("missing same-origin ws echo")??;
        assert_eq!(ws_reply.as_text(), Some("same-origin-ws"));
        ws.send(Message::close(Some(CloseCode::NORMAL_CLOSURE), "bye"))
            .await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), ws.next()).await;

        assert!(consumer.close_web_proxy(&s1.id).await);
        assert!(consumer.close_web_proxy(&s2.id).await);
        wait_port_closed(port1).await?;
        wait_port_closed(port2).await?;
        Ok::<_, ClientError>(())
    }
    .await;

    let cleanup = pair.close().await;
    upstream.close().await;
    assert!(
        result.is_ok() && cleanup.is_ok(),
        "primary={result:?}; cleanup={cleanup:?}"
    );
}
