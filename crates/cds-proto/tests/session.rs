use std::time::Duration;

use cds_proto::*;
use tokio::io::duplex;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

fn hello(name: &str, platform: Platform) -> Hello {
    Hello { name: name.into(), platform, version: "0.1.0".into(), caps: vec!["clipboard".into()] }
}

/// A Hello that outlives `join!`'s temporaries.
fn h(name: &str, platform: Platform) -> &'static Hello {
    Box::leak(Box::new(hello(name, platform)))
}

fn invite(mac: &Identity, offer: &PairingOffer) -> PairUri {
    PairUri {
        key: mac.public(),
        secret: offer.secret().clone(),
        name: "Mac".into(),
        addrs: vec!["127.0.0.1:1".parse().unwrap()],
    }
}

/// Pair `phone` with `mac` over an in-memory pipe and return both ends.
async fn paired_pair(mac: &Identity, phone: &Identity) -> (Accepted, Connection) {
    let offer = PairingOffer::new(PAIRING_TTL);
    let uri = invite(mac, &offer);
    let (a, b) = duplex(64 * 1024);
    let mac_hello = hello("Mac", Platform::Mac);
    let phone_hello = hello("Tab", Platform::Android);
    let (srv, cli) = tokio::join!(
        accept(a, mac, &mac_hello, |_| false, Some(&offer)),
        pair(b, phone, &uri, &phone_hello),
    );
    let (cli, _) = cli.unwrap();
    (srv.unwrap(), cli)
}

#[tokio::test]
async fn pairing_over_duplex() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let offer = PairingOffer::new(PAIRING_TTL);
    let uri = parse_pair_uri(&build_pair_uri(&invite(&mac, &offer)).unwrap()).unwrap();
    let (a, b) = duplex(64 * 1024);
    let (srv, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |_| false, Some(&offer)),
        pair(b, &phone, &uri, h("Tab", Platform::Android)),
    );
    let mut srv = srv.unwrap();
    let (mut cli, mac_hello) = cli.unwrap();
    assert!(srv.new_pairing);
    assert_eq!(srv.conn.peer(), phone.public());
    assert_eq!(srv.hello, hello("Tab", Platform::Android));
    assert_eq!(cli.peer(), mac.public());
    assert_eq!(mac_hello, hello("Mac", Platform::Mac));
    assert!(!offer.is_live(), "offer is single-use");

    let m = Message::Hello(hello("again", Platform::Other(7)));
    cli.send(&m).await.unwrap();
    assert_eq!(srv.conn.recv().await.unwrap(), m);
    srv.conn.sender().send(&m).await.unwrap();
    assert_eq!(cli.recv().await.unwrap(), m);

    // The used offer refuses a second phone.
    let (a, b) = duplex(64 * 1024);
    let other = Identity::generate();
    let (srv, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |_| false, Some(&offer)),
        pair(b, &other, &uri, h("Other", Platform::Android)),
    );
    assert!(matches!(srv, Err(Error::Rejected)), "{srv:?}");
    assert!(matches!(cli, Err(Error::Closed)), "{cli:?}");
}

#[tokio::test]
async fn pairing_and_reconnect_over_tcp() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let offer = PairingOffer::new(PAIRING_TTL);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut uri = invite(&mac, &offer);
    uri.addrs = vec![addr];
    let phone_key = phone.public();

    let server = async {
        let mut out = Vec::new();
        for _ in 0..2 {
            let (s, _) = listener.accept().await.unwrap();
            s.set_nodelay(true).unwrap();
            let mut acc = accept(s, &mac, h("Mac", Platform::Mac), |k| *k == phone_key, Some(&offer))
                .await
                .unwrap();
            let got = acc.conn.recv().await.unwrap();
            acc.conn.send(&got).await.unwrap();
            out.push(acc.new_pairing);
        }
        out
    };
    let client = async {
        let echo = Message::Hello(hello("echo", Platform::Android));
        let s = TcpStream::connect(addr).await.unwrap();
        let (mut c, mh) = pair(s, &phone, &uri, h("Tab", Platform::Android)).await.unwrap();
        assert_eq!(mh.name, "Mac");
        c.send(&echo).await.unwrap();
        assert_eq!(c.recv().await.unwrap(), echo);
        drop(c);

        let s = TcpStream::connect(addr).await.unwrap();
        let (mut c, mh) = connect(s, &phone, &mac.public(), h("Tab", Platform::Android)).await.unwrap();
        assert_eq!(mh.platform, Platform::Mac);
        c.send(&echo).await.unwrap();
        assert_eq!(c.recv().await.unwrap(), echo);
    };
    let (flags, ()) = tokio::join!(server, client);
    assert_eq!(flags, vec![true, false]);
}

#[tokio::test]
async fn reconnect_handshake() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let mac_key = mac.public();
    let phone_key = phone.public();
    let (a, b) = duplex(64 * 1024);
    let (srv, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |k| *k == phone_key, None),
        connect(b, &phone, &mac_key, h("Tab", Platform::Android)),
    );
    let srv = srv.unwrap();
    let (cli, h) = cli.unwrap();
    assert!(!srv.new_pairing);
    assert_eq!(srv.conn.peer(), phone_key);
    assert_eq!(srv.hello.name, "Tab");
    assert_eq!((cli.peer(), h.name.as_str()), (mac.public(), "Mac"));
}

#[tokio::test]
async fn reconnect_to_wrong_mac_fails() {
    let (mac, phone, impostor) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mac_key = mac.public();
    let (a, b) = duplex(64 * 1024);
    let (srv, cli) = tokio::join!(
        accept(a, &impostor, h("Mac", Platform::Mac), |_| true, None),
        connect(b, &phone, &mac_key, h("Tab", Platform::Android)),
    );
    assert!(matches!(srv, Err(Error::Rejected)), "{srv:?}");
    assert!(cli.is_err());
}

#[tokio::test]
async fn wrong_psk_fails() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let offer = PairingOffer::new(PAIRING_TTL);
    let mut uri = invite(&mac, &offer);
    uri.secret = PairSecret::generate();
    for _ in 0..MAX_PAIRING_FAILURES {
        let (a, b) = duplex(64 * 1024);
        let (srv, cli) = tokio::join!(
            accept(a, &mac, h("Mac", Platform::Mac), |_| false, Some(&offer)),
            pair(b, &phone, &uri, h("Tab", Platform::Android)),
        );
        assert!(matches!(srv, Err(Error::Rejected)), "{srv:?}");
        assert!(matches!(cli, Err(Error::Closed)), "{cli:?}");
    }
    assert!(!offer.is_live(), "too many wrong secrets close the offer");
}

#[tokio::test]
async fn pairing_with_wrong_mac_key_fails() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let offer = PairingOffer::new(PAIRING_TTL);
    let mut uri = invite(&mac, &offer);
    uri.key = Identity::generate().public();
    let (a, b) = duplex(64 * 1024);
    let (_, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |_| false, Some(&offer)),
        pair(b, &phone, &uri, h("Tab", Platform::Android)),
    );
    assert!(matches!(cli, Err(Error::PeerMismatch)), "{cli:?}");
    assert!(offer.is_live());
}

#[tokio::test]
async fn unpaired_key_rejected() {
    let (mac, phone, stranger) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mac_key = mac.public();
    let phone_key = phone.public();
    let (a, b) = duplex(64 * 1024);
    let (srv, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |k| *k == phone_key, None),
        connect(b, &stranger, &mac_key, h("X", Platform::Android)),
    );
    assert!(matches!(srv, Err(Error::Rejected)), "{srv:?}");
    // The server closed without a reply.
    assert!(matches!(cli, Err(Error::Closed)), "{cli:?}");

    // No offer open: a pairing attempt is refused the same way.
    let offer = PairingOffer::new(PAIRING_TTL);
    let uri = invite(&mac, &offer);
    let (a, b) = duplex(64 * 1024);
    let (srv, cli) = tokio::join!(
        accept(a, &mac, h("Mac", Platform::Mac), |_| false, None),
        pair(b, &stranger, &uri, h("X", Platform::Android)),
    );
    assert!(matches!(srv, Err(Error::Rejected)), "{srv:?}");
    assert!(matches!(cli, Err(Error::Closed)), "{cli:?}");
}

#[tokio::test]
async fn garbage_preamble_rejected() {
    use tokio::io::AsyncWriteExt;
    let mac = Identity::generate();
    let (a, mut b) = duplex(1024);
    b.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    let r = accept(a, &mac, h("Mac", Platform::Mac), |_| true, None).await;
    assert!(matches!(r, Err(Error::Protocol(_))), "{r:?}");
}

#[tokio::test]
async fn twenty_megabyte_message() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (mut srv, cli) = paired_pair(&mac, &phone).await;
    let big: Vec<u8> = (0..20_000_000u32).map(|i| i.wrapping_mul(2654435761) as u8).collect();
    let kind = 0x0102; // in the clipboard range
    let (sent, got) = tokio::join!(cli.send_envelope(kind, &big), srv.conn.recv_envelope());
    sent.unwrap();
    let got = got.unwrap();
    assert_eq!(got.kind, kind);
    assert!(got.body == big);
    // Empty and exact-frame-size bodies, then the connection still works.
    for len in [0, 65519 - 6, 65519 - 5, 65519, 2 * 65519] {
        let body = vec![7u8; len];
        let (s, g) = tokio::join!(cli.send_envelope(kind, &body), srv.conn.recv_envelope());
        s.unwrap();
        assert_eq!(g.unwrap().body.len(), len);
    }
    let too_big = vec![0u8; MAX_MESSAGE_LEN - 1];
    assert!(matches!(cli.send_envelope(kind, &too_big).await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn unknown_kind_is_skipped() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (mut srv, cli) = paired_pair(&mac, &phone).await;
    let m = Message::Hello(hello("after", Platform::Android));
    cli.send_envelope(0xF123, b"from the future").await.unwrap();
    cli.send(&m).await.unwrap();
    assert_eq!(srv.conn.recv().await.unwrap(), m);

    cli.send_envelope(0xF123, b"raw").await.unwrap();
    let env = srv.conn.recv_envelope().await.unwrap();
    assert_eq!((env.kind, env.body.as_slice()), (0xF123, &b"raw"[..]));
}

#[tokio::test(start_paused = true)]
async fn keepalive_timeout_fires() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (srv, mut cli) = paired_pair(&mac, &phone).await;
    // The Mac side never reads: no Pong, no Ping.
    let start = Instant::now();
    let r = cli.recv().await;
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    let waited = start.elapsed();
    assert!(waited >= DEAD_TIMEOUT && waited < DEAD_TIMEOUT + Duration::from_secs(1), "{waited:?}");
    assert!(matches!(cli.recv().await, Err(Error::Closed)));
    drop(srv);
}

#[tokio::test(start_paused = true)]
async fn keepalive_keeps_idle_session() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (mut srv, mut cli) = paired_pair(&mac, &phone).await;
    // Both sides idle but reading for 10 minutes: pings keep them alive.
    let idle = tokio::time::timeout(Duration::from_secs(600), async {
        tokio::select! {
            r = srv.conn.recv() => panic!("server: {r:?}"),
            r = cli.recv() => panic!("client: {r:?}"),
        }
    })
    .await;
    assert!(idle.is_err());
    let m = Message::Pong;
    cli.send(&m).await.unwrap();
    cli.send(&Message::Hello(hello("still here", Platform::Android))).await.unwrap();
    assert!(matches!(srv.conn.recv().await.unwrap(), Message::Hello(_)));
}

#[tokio::test(start_paused = true)]
async fn closed_peer_is_reported() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (srv, mut cli) = paired_pair(&mac, &phone).await;
    drop(srv);
    assert!(matches!(cli.recv().await, Err(Error::Closed)));
}

#[tokio::test]
async fn reconnect_helper_tries_addresses_until_one_works() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let (mac_key, phone_key) = (mac.public(), phone.public());
    // A port with nothing listening, then the real one, which starts late.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let server = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let l = TcpListener::bind(addr).await.unwrap();
        let (s, _) = l.accept().await.unwrap();
        accept(s, &mac, h("Mac", Platform::Mac), |k| *k == phone_key, None).await.unwrap()
    };
    let mut backoff = Backoff::new(Duration::from_millis(50), Duration::from_millis(200));
    let addrs = [dead, addr];
    let client = reconnect(&addrs, &phone, &mac_key, h("Tab", Platform::Android), &mut backoff);
    let (srv, (cli, mh)) = tokio::join!(server, client);
    assert_eq!(srv.conn.peer(), phone_key);
    assert_eq!((cli.peer(), mh.name.as_str()), (mac_key, "Mac"));
}

#[tokio::test]
async fn pair_any_over_tcp() {
    let (mac, phone) = (Identity::generate(), Identity::generate());
    let offer = PairingOffer::new(PAIRING_TTL);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut uri = invite(&mac, &offer);
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    uri.addrs = vec![dead, l.local_addr().unwrap()];
    let server = async {
        let (s, _) = l.accept().await.unwrap();
        accept(s, &mac, h("Mac", Platform::Mac), |_| false, Some(&offer)).await.unwrap()
    };
    let (srv, cli) = tokio::join!(server, pair_any(&uri, &phone, h("Tab", Platform::Android)));
    assert!(srv.new_pairing);
    assert_eq!(cli.unwrap().0.peer(), mac.public());
}
