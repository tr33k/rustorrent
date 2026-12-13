//! Port mapping against a pretend router on loopback. Nothing here sends multicast or touches the
//! machine's real router.
use rustorrent::engine::{Engine, EngineConfig, PortMapping, UtpMode};
use rustorrent::upnp::{Gateway, Protocol, UpnpConfig, UpnpError};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

#[derive(Default, Clone)]
struct Behaviour {
    /// Refuse every mapping with this code.
    refuse: Option<u16>,
    /// Refuse leases, like old routers do.
    permanent_only: bool,
    chunked: bool,
    /// Announce a description on this host instead of our own.
    location_host: Option<&'static str>,
    control_url: Option<&'static str>,
}

struct Router {
    cfg: UpnpConfig,
    /// `action protocol port lease` of every request, in order.
    log: Arc<Mutex<Vec<String>>>,
}

impl Router {
    async fn start(b: Behaviour) -> Router {
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ssdp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = UpnpConfig {
            ssdp: ssdp.local_addr().unwrap(),
            search_timeout: Duration::from_millis(500),
            lease: Duration::from_millis(3000),
            retry: Duration::from_millis(100),
            ..Default::default()
        };
        let at = http.local_addr().unwrap();
        let host = b.location_host.map_or(at.to_string(), |h| format!("{h}:{}", at.port()));
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok((_, from)) = ssdp.recv_from(&mut buf).await {
                let reply = format!("HTTP/1.1 200 OK\r\nST: x\r\nLocation: http://{host}/desc.xml\r\n\r\n");
                let _ = ssdp.send_to(reply.as_bytes(), from).await;
            }
        });
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = http.accept().await {
                let (b, seen) = (b.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let text = loop {
                        if s.read_buf(&mut req).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let text = String::from_utf8_lossy(&req).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let want = head
                                .lines()
                                .find_map(|l| l.strip_prefix("Content-Length: "))
                                .map_or(0, |v| v.parse().unwrap());
                            if body.len() >= want {
                                break text;
                            }
                        }
                    };
                    let (status, body) = answer(&b, &seen, &text);
                    let reply = if b.chunked {
                        format!(
                            "HTTP/1.1 {status} X\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                            body.len()
                        )
                    } else {
                        format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                    };
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        Router { cfg, log }
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

fn answer(b: &Behaviour, log: &Mutex<Vec<String>>, request: &str) -> (u16, String) {
    if request.starts_with("GET /desc.xml ") {
        let control = b.control_url.unwrap_or("ctl");
        return (
            200,
            format!(
                "<root><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
                 <controlURL>{control}</controlURL></service></root>"
            ),
        );
    }
    assert!(request.starts_with("POST /ctl "), "{request}");
    let field = |name: &str| {
        let open = format!("<{name}>");
        request.split_once(&open).map_or("", |(_, r)| r.split('<').next().unwrap()).to_string()
    };
    let action = request.split_once("#").unwrap().1.split('"').next().unwrap().to_string();
    let (protocol, port, lease) = (field("NewProtocol"), field("NewExternalPort"), field("NewLeaseDuration"));
    log.lock().unwrap().push(format!("{action} {protocol} {port} {lease}").trim().to_string());
    let fault = |code: u16| {
        (500, format!("<s:Fault><errorCode>{code}</errorCode><errorDescription>no</errorDescription></s:Fault>"))
    };
    match action.as_str() {
        "GetExternalIPAddress" => (200, "<NewExternalIPAddress>203.0.113.9</NewExternalIPAddress>".into()),
        "AddPortMapping" => {
            assert_eq!((field("NewInternalPort"), field("NewInternalClient")), (port, "127.0.0.1".to_string()));
            match b.refuse {
                Some(code) => fault(code),
                None if b.permanent_only && lease != "0" => fault(725),
                None => (200, String::new()),
            }
        }
        _ => (200, String::new()),
    }
}

fn engine_cfg(upnp: UpnpConfig) -> EngineConfig {
    EngineConfig { listen: Some("127.0.0.1:0".parse().unwrap()), upnp: Some(upnp), ..Default::default() }
}

async fn settle(engine: &Engine, want: impl Fn(&PortMapping) -> bool) -> PortMapping {
    for _ in 0..300 {
        let m = engine.port_mapping();
        if want(&m) {
            return m;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("port mapping stayed {:?}", engine.port_mapping());
}

fn count(log: &[String], start: &str) -> usize {
    log.iter().filter(|l| l.starts_with(start)).count()
}

#[tokio::test]
async fn ports_are_forwarded_renewed_and_removed() {
    let router = Router::start(Behaviour::default()).await;
    let engine = Engine::start(engine_cfg(router.cfg.clone())).await.unwrap();
    let tcp = engine.listen_addr().unwrap().port();
    let udp = engine.utp_addr().unwrap().port();
    let m = settle(&engine, |m| matches!(m, PortMapping::Mapped { .. })).await;
    assert_eq!(
        m,
        PortMapping::Mapped {
            external_ip: Some("203.0.113.9".parse().unwrap()),
            ports: vec![(Protocol::Tcp, tcp), (Protocol::Udp, udp)],
            permanent: false,
        }
    );
    tokio::time::sleep(Duration::from_millis(2000)).await; // past half the lease
    assert!(count(&router.log(), "AddPortMapping TCP") >= 2, "{:?}", router.log());
    assert_eq!(count(&router.log(), "Delete"), 0);

    assert!(engine.shutdown_graceful(Duration::from_secs(5)).await);
    let log = router.log();
    assert!(log.contains(&format!("DeletePortMapping TCP {tcp}")), "{log:?}");
    assert!(log.contains(&format!("DeletePortMapping UDP {udp}")), "{log:?}");
    assert_eq!(count(&log, "Delete"), 2);
}

#[tokio::test]
async fn a_router_without_leases_gets_permanent_mappings_that_are_still_removed() {
    let router = Router::start(Behaviour { permanent_only: true, chunked: true, ..Default::default() }).await;
    let engine = Engine::start(engine_cfg(router.cfg.clone())).await.unwrap();
    let m = settle(&engine, |m| matches!(m, PortMapping::Mapped { .. })).await;
    assert!(matches!(m, PortMapping::Mapped { permanent: true, .. }), "{m:?}");
    assert!(engine.shutdown_graceful(Duration::from_secs(5)).await);
    assert_eq!(count(&router.log(), "Delete"), 2);
}

#[tokio::test]
async fn a_refusal_is_reported_and_nothing_of_anyone_elses_is_removed() {
    let router = Router::start(Behaviour { refuse: Some(718), ..Default::default() }).await;
    let engine = Engine::start(engine_cfg(router.cfg.clone())).await.unwrap();
    let m = settle(&engine, |m| matches!(m, PortMapping::Failed(_))).await;
    assert!(matches!(&m, PortMapping::Failed(why) if why.contains("another device")), "{m:?}");
    assert!(engine.shutdown_graceful(Duration::from_secs(5)).await);
    assert_eq!(count(&router.log(), "Delete"), 0);
}

#[tokio::test]
async fn replies_that_point_elsewhere_are_ignored() {
    for b in [
        Behaviour { location_host: Some("127.0.0.2"), ..Default::default() },
        Behaviour { location_host: Some("8.8.8.8"), ..Default::default() },
        Behaviour { control_url: Some("http://8.8.8.8/ctl"), ..Default::default() },
    ] {
        let router = Router::start(b).await;
        let found = Gateway::discover(&router.cfg).await;
        assert!(matches!(found, Err(UpnpError::NoGateway | UpnpError::Bad(_))), "{found:?}");
        assert!(router.log().is_empty());
    }
}

#[tokio::test]
async fn nothing_is_asked_of_the_router_unless_there_is_a_port_to_forward() {
    let router = Router::start(Behaviour::default()).await;
    let engine =
        Engine::start(EngineConfig { upnp: Some(router.cfg.clone()), utp: UtpMode::Off, ..Default::default() })
            .await
            .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(engine.port_mapping(), PortMapping::Off);
    assert!(router.log().is_empty());
}

#[tokio::test]
async fn no_router_means_a_clear_report_and_a_quick_exit() {
    let nobody: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let cfg = UpnpConfig { ssdp: nobody, search_timeout: Duration::from_millis(200), ..Default::default() };
    let engine = Engine::start(engine_cfg(cfg)).await.unwrap();
    let m = settle(&engine, |m| matches!(m, PortMapping::Failed(_))).await;
    assert!(matches!(&m, PortMapping::Failed(why) if why.contains("no router")), "{m:?}");
    assert!(engine.shutdown_graceful(Duration::from_secs(2)).await);
}
