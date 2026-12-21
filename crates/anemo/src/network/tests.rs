use crate::{
    types::PeerEvent, AuthPrivateKey, AuthPublicKey, Config, KeyExchange, Network, NetworkRef,
    PeerId, ProbeOutcome, Request, Response, Result,
};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures::FutureExt;
use std::{convert::Infallible, time::Duration};
use tower::{util::BoxCloneService, ServiceExt};
use tracing::trace;

#[tokio::test]
async fn basic_network() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let msg = b"The Way of Kings";

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let peer = network_1.connect(network_2.local_addr()).await?;
    let response = network_1
        .rpc(peer, Request::new(msg.as_ref().into()))
        .await?;
    assert_eq!(response.into_body(), msg.as_ref());

    let msg = b"Words of Radiance";
    let peer_id_1 = network_1.peer_id();
    let response = network_2
        .rpc(peer_id_1, Request::new(msg.as_ref().into()))
        .await?;
    assert_eq!(response.into_body(), msg.as_ref());
    Ok(())
}

#[tokio::test]
async fn connect() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let peer = network_1.connect(network_2.local_addr()).await?;
    assert_eq!(peer, network_2.peer_id());

    Ok(())
}

#[tokio::test]
async fn connect_with_peer_id() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let peer = network_1
        .connect_with_peer_id(network_2.local_addr(), network_2.peer_id())
        .await?;
    assert_eq!(peer, network_2.peer_id());

    Ok(())
}

#[tokio::test]
async fn connect_with_invalid_peer_id() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;
    let network_3 = build_network()?;

    // Try to dial network 2, but with network 3's peer id
    network_1
        .connect_with_peer_id(network_2.local_addr(), network_3.peer_id())
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn connect_with_invalid_peer_id_ensure_server_doesnt_succeed() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;
    let network_3 = build_network()?;

    let (mut subscriber_2, _) = network_2.subscribe().unwrap();

    // Try to dial network 2, but with network 3's peer id
    network_1
        .connect_with_peer_id(network_2.local_addr(), network_3.peer_id())
        .await
        .unwrap_err();

    tokio::task::yield_now().await;

    // network 2 dialing 3 should succeed
    network_2
        .connect_with_peer_id(network_3.local_addr(), network_3.peer_id())
        .await
        .unwrap();

    assert_eq!(
        subscriber_2.try_recv(),
        Ok(PeerEvent::NewPeer(network_3.peer_id()))
    );

    drop(network_2);

    assert_eq!(
        subscriber_2.recv().await,
        Ok(PeerEvent::LostPeer(
            network_3.peer_id(),
            crate::types::DisconnectReason::LocallyClosed
        )),
    );
    assert_eq!(
        subscriber_2.recv().await,
        Err(tokio::sync::broadcast::error::RecvError::Closed),
    );

    Ok(())
}

#[tokio::test]
async fn probe_address_reachable_and_identity_match() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let prober = build_network()?;
    let target = build_network()?;

    let outcome = prober
        .probe_address(target.local_addr(), target.peer_id())
        .await;
    assert_eq!(outcome, ProbeOutcome::Reachable);

    // A probe must never join the peer set on either side.
    assert!(prober.peers().is_empty());
    assert!(target.peers().is_empty());

    Ok(())
}

#[tokio::test]
async fn probe_address_identity_mismatch() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let prober = build_network()?;
    let target = build_network()?;
    let other = build_network()?;

    // Probe the target's address but expect a different peer's identity.
    let outcome = prober
        .probe_address(target.local_addr(), other.peer_id())
        .await;
    assert_eq!(outcome, ProbeOutcome::WrongIdentity);

    assert!(target.peers().is_empty());

    Ok(())
}

#[tokio::test]
async fn probe_address_unreachable() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    // Use a short connect timeout so the probe to a dead address returns promptly.
    let prober = build_network_with_config(Config {
        connect_timeout_ms: Some(300),
        ..Default::default()
    })?;

    // A bound UDP socket that never speaks QUIC: packets are delivered and dropped, so the
    // handshake never completes and the probe times out.
    let dead_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_socket.local_addr().unwrap();

    let outcome = prober.probe_address(dead_addr, prober.peer_id()).await;
    assert_eq!(outcome, ProbeOutcome::Timeout);

    Ok(())
}

#[tokio::test]
async fn probe_does_not_disrupt_existing_connection() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let prober = build_network()?;
    let target = build_network()?;

    // Establish a production connection from the prober to the target.
    let (mut target_events, _) = target.subscribe().unwrap();
    let peer = prober.connect(target.local_addr()).await?;
    assert_eq!(peer, target.peer_id());
    assert_eq!(
        target_events.recv().await,
        Ok(PeerEvent::NewPeer(prober.peer_id()))
    );

    // Probe the target from the same node that already holds a connection to it. This is the case
    // the probe SNI marker must make safe: were the probe admitted as a peer, `add_peer` would
    // tie-break against the existing connection and could drop it.
    let outcome = prober
        .probe_address(target.local_addr(), target.peer_id())
        .await;
    assert_eq!(outcome, ProbeOutcome::Reachable);

    // Give the target a chance to (incorrectly) process the probe as a peer.
    tokio::task::yield_now().await;

    // The production connection is intact: no LostPeer event, peer still present, RPC still works.
    assert!(matches!(
        target_events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert!(target.peers().contains(&prober.peer_id()));
    assert!(prober.peers().contains(&target.peer_id()));

    let msg = b"still here";
    let response = prober
        .rpc(target.peer_id(), Request::new(msg.as_ref().into()))
        .await?;
    assert_eq!(response.into_body(), msg.as_ref());

    Ok(())
}

#[tokio::test]
async fn connect_with_hostname() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;
    let network_3 = build_network()?;

    let peer = network_1
        .connect_with_peer_id(
            ("localhost", network_2.local_addr().port()),
            network_2.peer_id(),
        )
        .await?;
    assert_eq!(peer, network_2.peer_id());

    let peer = network_1
        .connect_with_peer_id(
            format!("localhost:{}", network_3.local_addr().port()),
            network_3.peer_id(),
        )
        .await?;
    assert_eq!(peer, network_3.peer_id());

    Ok(())
}

#[tokio::test]
async fn max_concurrent_connections_0() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    // Setup a network which disallows all incoming connections
    let config = crate::Config {
        max_concurrent_connections: Some(0),
        ..Default::default()
    };
    let network_1 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .config(config)
        .start(echo_service())?;

    let network_2 = build_network()?;

    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn max_concurrent_connections_1() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    // Setup a network which disallows all incoming connections
    let config = crate::Config {
        max_concurrent_connections: Some(1),
        ..Default::default()
    };
    let network_1 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .config(config)
        .start(echo_service())?;

    let network_2 = build_network()?;
    let network_3 = build_network()?;

    // first connection succeeds
    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await
        .unwrap();

    // second connection fails
    network_3
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await
        .unwrap_err();

    // explicitly making an outbound connection bypasses this limit
    network_1
        .connect_with_peer_id(network_3.local_addr(), network_3.peer_id())
        .await
        .unwrap();

    Ok(())
}

#[tokio::test]
async fn reject_peer_with_affinity_never() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    // Configure peer 2 with affinity never
    let peer_info_2 = crate::types::PeerInfo {
        peer_id: network_2.peer_id(),
        affinity: crate::types::PeerAffinity::Never,
        address: vec![],
    };
    network_1.known_peers().insert(peer_info_2);

    // When peer 2 tries to connect peer 1 will reject it
    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn peers_with_affinity_never_are_not_dialed_in_the_background() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;
    let network_3 = build_network()?;
    let network_4 = build_network()?;

    let mut subscriber_1 = network_1.subscribe()?.0;

    // Configure peer 2 with affinity never
    let peer_info_2 = crate::types::PeerInfo {
        peer_id: network_2.peer_id(),
        affinity: crate::types::PeerAffinity::Never,
        address: vec![],
    };
    network_1.known_peers().insert(peer_info_2);
    // Configure peer 3 with high affinity
    let peer_info_3 = crate::types::PeerInfo {
        peer_id: network_3.peer_id(),
        affinity: crate::types::PeerAffinity::High,
        address: vec![network_3.local_addr().into()],
    };
    network_1.known_peers().insert(peer_info_3);
    // Configure peer 4 with Allowed affinity
    let peer_info_4 = crate::types::PeerInfo {
        peer_id: network_4.peer_id(),
        affinity: crate::types::PeerAffinity::Allowed,
        address: vec![network_4.local_addr().into()],
    };
    network_1.known_peers().insert(peer_info_4);

    // When peer 2 tries to connect peer 1 will reject it
    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await
        .unwrap_err();

    // We only ever see connections being made/lost with peer 3 and not peer 2 or 4
    let peer_id_3 = network_3.peer_id();
    assert_eq!(PeerEvent::NewPeer(peer_id_3), subscriber_1.recv().await?);

    drop(network_3);

    assert_eq!(
        PeerEvent::LostPeer(peer_id_3, crate::types::DisconnectReason::ApplicationClosed),
        subscriber_1.recv().await?
    );

    Ok(())
}

fn build_network() -> Result<Network> {
    build_network_with_addr("localhost:0")
}

fn build_network_with_addr(addr: &str) -> Result<Network> {
    let network = Network::bind(addr)
        .random_private_key()
        .server_name("test")
        .start(echo_service())?;

    trace!(
        address =% network.local_addr(),
        peer_id =% network.peer_id(),
        "starting network"
    );

    Ok(network)
}

fn echo_service() -> BoxCloneService<Request<Bytes>, Response<Bytes>, Infallible> {
    let handle = move |request: Request<Bytes>| async move {
        trace!("received: {}", request.body().escape_ascii());
        let response = Response::new(request.into_body());
        Result::<Response<Bytes>, Infallible>::Ok(response)
    };

    tower::service_fn(handle).boxed_clone()
}

#[tokio::test]
async fn ip6_calling_ip4() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network_with_addr("[::]:0")?;
    let network_2 = build_network_with_addr("127.0.0.1:0")?;

    let msg = b"The Way of Kings";
    let peer = network_1.connect(network_2.local_addr()).await?;
    let response = network_1
        .rpc(peer, Request::new(msg.as_ref().into()))
        .await?;

    println!("{}", response.body().escape_ascii());

    Ok(())
}

#[tokio::test]
async fn localhost_calling_anyaddr() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network_with_addr("0.0.0.0:0")?;
    let network_2 = build_network_with_addr("127.0.0.1:0")?;

    let msg = b"The Way of Kings";
    let peer = network_2
        .connect((std::net::Ipv4Addr::LOCALHOST, network_1.local_addr().port()))
        .await?;

    let response = network_2
        .rpc(peer, Request::new(msg.as_ref().into()))
        .await?;

    println!("{}", response.body().escape_ascii());

    let response = network_1
        .rpc(network_2.peer_id(), Request::new(msg.as_ref().into()))
        .await?;

    println!("{}", response.body().escape_ascii());

    Ok(())
}

#[tokio::test]
async fn dropped_connection() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let msg = b"The Way of Kings";
    let peer = network_1.connect(network_2.local_addr()).await?;
    let response = network_1
        .rpc(peer, Request::new(msg.as_ref().into()))
        .await?;

    println!("{}", response.body().escape_ascii());

    let mut peer = network_1.peer(peer).unwrap();

    drop(network_2);

    peer.rpc(Request::new(msg.as_ref().into()))
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn basic_connectivity_check() -> Result<()> {
    use crate::types::{DisconnectReason, PeerEvent::*};

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let peer_id_1 = network_1.peer_id();
    let peer_id_2 = network_2.peer_id();

    let peer_info_2 = crate::types::PeerInfo {
        peer_id: peer_id_2,
        affinity: crate::types::PeerAffinity::High,
        address: vec![network_2.local_addr().into()],
    };
    let mut subscriber_1 = network_1.subscribe()?.0;
    let mut subscriber_2 = network_2.subscribe()?.0;

    network_1.known_peers().insert(peer_info_2);

    assert_eq!(NewPeer(peer_id_2), subscriber_1.recv().await?);
    assert_eq!(NewPeer(peer_id_1), subscriber_2.recv().await?);

    network_1.known_peers().remove(&peer_id_2).unwrap();
    network_1.disconnect(peer_id_2)?;

    assert_eq!(
        LostPeer(peer_id_2, DisconnectReason::Requested),
        subscriber_1.recv().await?
    );
    assert_eq!(
        LostPeer(peer_id_1, DisconnectReason::ApplicationClosed),
        subscriber_2.recv().await?
    );

    Ok(())
}

#[tokio::test]
async fn basic_connectivity_check_with_allowlist_affinity() -> Result<()> {
    use crate::types::PeerEvent::*;

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let network_2 = build_network()?;

    let peer_id_1 = network_1.peer_id();
    let peer_id_2 = network_2.peer_id();

    let mut subscriber_1 = network_1.subscribe()?.0;
    let mut subscriber_2 = network_2.subscribe()?.0;

    network_1.known_peers().insert(crate::types::PeerInfo {
        peer_id: peer_id_2,
        affinity: crate::types::PeerAffinity::Allowed,
        address: vec![network_2.local_addr().into()],
    });

    network_2.known_peers().insert(crate::types::PeerInfo {
        peer_id: peer_id_1,
        affinity: crate::types::PeerAffinity::Allowed,
        address: vec![network_1.local_addr().into()],
    });
    // Peers shouldn't connect each other.
    let mut timeout = tokio::time::sleep(Duration::from_secs(5)).boxed();
    tokio::select! {
        _ = subscriber_1.recv() => return Err(anyhow::anyhow!("peer 1 should not have received a peer event")),
        _ = subscriber_2.recv() => return Err(anyhow::anyhow!("peer 2 should not have received a peer event")),
        _ = &mut timeout => (),
    };

    // Now remove peer2 from network1 and add it back as High affinity.
    network_1.known_peers().remove(&peer_id_2).unwrap();
    network_1.known_peers().insert(crate::types::PeerInfo {
        peer_id: peer_id_2,
        affinity: crate::types::PeerAffinity::High,
        address: vec![network_2.local_addr().into()],
    });

    // Expect both to have new peer events.
    assert_eq!(NewPeer(peer_id_2), subscriber_1.recv().await?);
    assert_eq!(NewPeer(peer_id_1), subscriber_2.recv().await?);

    Ok(())
}

#[tokio::test]
async fn test_network_isolation() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test1")
        .start(echo_service())?;
    let network_2 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test2")
        .start(echo_service())?;
    let network_3 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test2")
        .start(echo_service())?;

    assert!(network_2.connect(network_1.local_addr()).await.is_err());
    assert!(network_1.connect(network_2.local_addr()).await.is_err());
    assert!(network_2.connect(network_3.local_addr()).await.is_ok());
    assert!(network_2.connect(network_2.local_addr()).await.is_ok());

    let network_4 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test3")
        .alternate_server_name("test3dot1")
        .start(echo_service())?;
    let network_5 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test3")
        .start(echo_service())?;
    let network_6 = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test3dot1")
        .start(echo_service())?;

    // network_4 and network_5 talk to each other with "test3"
    assert!(network_4.connect(network_5.local_addr()).await.is_ok());
    assert!(network_5.connect(network_4.local_addr()).await.is_ok());

    // network_4 accepts "test3dot1" as server but can't init connection to network_6 as client
    assert!(network_4.connect(network_6.local_addr()).await.is_err());
    assert!(network_6.connect(network_4.local_addr()).await.is_ok());

    // network_5 and network_6 can't talk to each other
    assert!(network_5.connect(network_6.local_addr()).await.is_err());
    assert!(network_6.connect(network_5.local_addr()).await.is_err());

    Ok(())
}

// Ensure that when all Network handles are dropped that the network is shutdown
#[tokio::test]
async fn drop_shutdown() -> Result<()> {
    use tokio::sync::mpsc::error::TryRecvError;

    let _guard = crate::init_tracing_for_testing();

    let (sender, mut receiver) = tokio::sync::mpsc::channel::<()>(1);

    let service = {
        let handle = move |request: Request<Bytes>| {
            let sender = sender.clone();
            async move {
                let _sender = sender;
                let response = Response::new(request.into_body());
                Result::<Response<Bytes>, Infallible>::Ok(response)
            }
        };

        tower::service_fn(handle)
    };

    let network = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .start(service)?;

    let network_2 = build_network()?;

    let peer = network_2.connect(network.local_addr()).await?;
    let _response = network_2.rpc(peer, Request::new(Bytes::new())).await?;

    assert_eq!(Err(TryRecvError::Empty), receiver.try_recv());

    let network_ref = network.downgrade();

    // Just check to see if upgrade is successful
    assert!(network_ref.upgrade().is_some());

    drop(network);

    // Now network upgrading should fail
    assert!(network_ref.upgrade().is_none());

    // And the network should eventually be completely stopped
    assert_eq!(None, receiver.recv().await);
    assert_eq!(Err(TryRecvError::Disconnected), receiver.try_recv());

    let err = network_2
        .rpc(peer, Request::new(Bytes::new()))
        .await
        .unwrap_err();

    tracing::info!("err: {err}");

    Ok(())
}

#[tokio::test]
async fn explicit_shutdown() -> Result<()> {
    use tokio::sync::mpsc::error::TryRecvError;

    let _guard = crate::init_tracing_for_testing();

    let (sender, mut receiver) = tokio::sync::mpsc::channel::<()>(1);

    let service = {
        let handle = move |request: Request<Bytes>| {
            let sender = sender.clone();
            async move {
                let _sender = sender;
                let response = Response::new(request.into_body());
                Result::<Response<Bytes>, Infallible>::Ok(response)
            }
        };

        tower::service_fn(handle)
    };

    let network = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .start(service)?;

    let network_2 = build_network()?;

    let peer = network_2.connect(network.local_addr()).await?;
    let _response = network_2.rpc(peer, Request::new(Bytes::new())).await?;

    assert_eq!(Err(TryRecvError::Empty), receiver.try_recv());

    let network_ref = network.downgrade();

    // Just check to see if upgrade is successful
    assert!(network_ref.upgrade().is_some());

    // shutdown the network
    network.shutdown().await?;

    // Now network upgrading should fail
    assert!(network_ref.upgrade().is_none());

    // And all clones of the service should have been dropped by now
    assert_eq!(Err(TryRecvError::Disconnected), receiver.try_recv());

    let err = network_2
        .rpc(peer, Request::new(Bytes::new()))
        .await
        .unwrap_err();

    tracing::info!("err: {err}");

    Ok(())
}

#[tokio::test]
async fn subscribe_channel_closes_on_shutdown() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();
    let network = build_network()?;
    let mut subscriber = network.subscribe()?.0;

    drop(network);

    assert_eq!(
        Err(tokio::sync::broadcast::error::RecvError::Closed),
        subscriber.recv().await
    );

    Ok(())
}

#[tokio::test]
async fn subscribe_channel_closes_on_explicit_shutdown() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();
    let network = build_network()?;
    let mut subscriber = network.subscribe()?.0;

    network.shutdown().await?;

    assert_eq!(
        Err(tokio::sync::broadcast::error::TryRecvError::Closed),
        subscriber.try_recv(),
    );

    assert!(network.subscribe().is_err());

    Ok(())
}

// Test to verify that anemo will perform an early termination of a request handler in the event
// that the requesting side terminated the RPC prematurely, perhaps due to a timeout.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn early_termination_of_request_handlers() {
    use std::time::Duration;
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    const HANDLER_SLEEP: u64 = 100;

    let _guard = crate::init_tracing_for_testing();

    let (sender, mut receiver) = mpsc::channel::<oneshot::Receiver<()>>(1);

    let service = {
        let handle = move |request: Request<Bytes>| {
            let sender = sender.clone();
            async move {
                let (_sender, receiver) = oneshot::channel();
                sender.send(receiver).await.unwrap();
                tokio::time::sleep(Duration::from_secs(HANDLER_SLEEP)).await;
                let response = Response::new(request.into_body());
                Result::<Response<Bytes>, Infallible>::Ok(response)
            }
        };

        tower::service_fn(handle)
    };

    let network = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .start(service)
        .unwrap();

    let network_2 = build_network().unwrap();

    let peer = network_2.connect(network.local_addr()).await.unwrap();

    let client_fut = async {
        timeout(
            Duration::from_secs(1),
            network_2.rpc(peer, Request::new(Bytes::new())),
        )
        .await
        .unwrap_err();
    };

    let server_fut = async {
        use tokio::sync::oneshot::error::TryRecvError;

        let mut receiver = receiver.recv().await.unwrap();
        assert_eq!(Err(TryRecvError::Empty), receiver.try_recv());

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(Err(TryRecvError::Closed), receiver.try_recv());
    };

    futures::future::join(client_fut, server_fut).await;
}

#[tokio::test]
async fn user_provided_client_service_layer() {
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::{Context, Poll},
    };
    use tower::{
        layer::{layer_fn, Layer},
        Service,
    };

    #[derive(Clone)]
    pub struct CounterService<S> {
        counter: Arc<AtomicUsize>,
        service: S,
    }

    impl<S, Request> Service<Request> for CounterService<S>
    where
        S: Service<Request>,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.service.poll_ready(cx)
        }

        fn call(&mut self, request: Request) -> Self::Future {
            // Increment the count
            self.counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            self.service.call(request)
        }
    }

    let create_network = || {
        let server_counter = Arc::new(AtomicUsize::new(0));
        let server_counter_clone = server_counter.clone();
        let server_layer = layer_fn(move |service| CounterService {
            service,
            counter: server_counter_clone.clone(),
        });
        let client_counter = Arc::new(AtomicUsize::new(0));
        let client_counter_clone = client_counter.clone();
        let client_layer = layer_fn(move |service| CounterService {
            service,
            counter: client_counter_clone.clone(),
        });

        (
            Network::bind("localhost:0")
                .server_name("test")
                .outbound_request_layer(client_layer)
                .random_private_key()
                .start(server_layer.layer(echo_service()))
                .unwrap(),
            server_counter,
            client_counter,
        )
    };

    let _guard = crate::init_tracing_for_testing();

    let (network_1, server_counter_1, client_counter_1) = create_network();
    let (network_2, server_counter_2, client_counter_2) = create_network();

    let peer_id = network_1.connect(network_2.local_addr()).await.unwrap();

    let request = Request::new(Bytes::from_static(b"hello"));
    let _ = network_1
        .peer(peer_id)
        .unwrap()
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(0, server_counter_1.load(Ordering::SeqCst));
    assert_eq!(1, client_counter_1.load(Ordering::SeqCst));
    assert_eq!(1, server_counter_2.load(Ordering::SeqCst));
    assert_eq!(0, client_counter_2.load(Ordering::SeqCst));

    let request = Request::new(Bytes::from_static(b"hello"));
    let _ = network_2
        .peer(network_1.peer_id())
        .unwrap()
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(1, server_counter_1.load(Ordering::SeqCst));
    assert_eq!(1, client_counter_1.load(Ordering::SeqCst));
    assert_eq!(1, server_counter_2.load(Ordering::SeqCst));
    assert_eq!(1, client_counter_2.load(Ordering::SeqCst));
}

// Verify that we properly include a `NetworkRef` as an extension to request handlers
#[tokio::test]
async fn network_ref_via_extension() -> Result<()> {
    let svc = tower::service_fn(|req: Request<Bytes>| async move {
        let network_ref = req.extensions().get::<NetworkRef>().unwrap();
        let count = network_ref.upgrade().unwrap().peers().len();
        let mut buf = BytesMut::new();
        buf.put_u8(count as u8);
        Ok::<_, Infallible>(Response::new(buf.freeze()))
    });

    let network_1 = Network::bind("localhost:0")
        .server_name("test")
        .random_private_key()
        .start(svc)?;
    let network_2 = build_network()?;

    let peer = network_2.connect(network_1.local_addr()).await?;
    let mut response = network_2
        .rpc(peer, Request::new(Bytes::new()))
        .await?
        .into_inner();

    assert_eq!(1, response.get_u8());

    Ok(())
}

/// A network with a separate key on record for itself, and that key the way a peer would record
/// it.
fn build_network_with_auth_key(config: Config) -> Result<(Network, AuthPublicKey)> {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut seed);
    let auth_private_key = AuthPrivateKey::MlDsa44(seed);

    let network = Network::bind("localhost:0")
        .random_private_key()
        .auth_private_key(auth_private_key.clone())
        .server_name("test")
        .config(config)
        .start(echo_service())?;
    let auth_public_key = auth_private_key.public_key();
    record_auth_key(&network, network.peer_id(), &auth_public_key);

    Ok((network, auth_public_key))
}

fn record_auth_key(network: &Network, peer_id: PeerId, auth_public_key: &AuthPublicKey) {
    network
        .known_peers()
        .add_auth_key(peer_id, auth_public_key.clone());
}

/// A key no one holds.
fn unheld_key(seed: u8) -> AuthPublicKey {
    AuthPrivateKey::MlDsa44([seed; 32]).public_key()
}

#[tokio::test]
async fn recorded_auth_key_is_enforced() -> Result<()> {
    use crate::types::PeerEvent::*;

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let (network_2, key_2) = build_network_with_auth_key(Config::default())?;
    let (network_3, _) = build_network_with_auth_key(Config::default())?;
    let network_4 = build_network()?;
    let mut subscriber_1 = network_1.subscribe()?.0;

    // Peer 2 is recorded with its own key. Peer 3 is recorded with another key, and peer 4 with
    // a key though it has none.
    record_auth_key(&network_1, network_2.peer_id(), &key_2);
    record_auth_key(&network_1, network_3.peer_id(), &unheld_key(3));
    record_auth_key(&network_1, network_4.peer_id(), &unheld_key(4));

    // Peer 2 gets in with its key whoever dials.
    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await?;
    assert_eq!(NewPeer(network_2.peer_id()), subscriber_1.recv().await?);
    network_1.disconnect(network_2.peer_id())?;
    network_1
        .connect_with_peer_id(network_2.local_addr(), network_2.peer_id())
        .await?;
    assert_eq!(
        network_1
            .probe_address(network_2.local_addr(), network_2.peer_id())
            .await,
        ProbeOutcome::Reachable
    );

    // Peers 3 and 4 hold the right PeerId key, and that is not enough in either direction.
    for peer in [&network_3, &network_4] {
        network_1
            .connect_with_peer_id(peer.local_addr(), peer.peer_id())
            .await
            .unwrap_err();
        network_1.connect(peer.local_addr()).await.unwrap_err();
        peer.connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
            .await
            .unwrap_err();
        assert_eq!(
            network_1
                .probe_address(peer.local_addr(), peer.peer_id())
                .await,
            ProbeOutcome::WrongIdentity
        );
    }
    assert_eq!(network_1.peers(), vec![network_2.peer_id()]);

    Ok(())
}

/// A node with no keys on record, like a CLI or a full node that knows a peer only by address,
/// can't tell whose a separate key is, so it does not ask for that cert. A keyed peer then shows
/// the cert of its PeerId key, and they connect both ways.
#[tokio::test]
async fn node_without_records_connects_to_a_keyed_peer() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network = build_network()?;
    let (keyed, _) = build_network_with_auth_key(Config::default())?;
    // So the keyed peer asks for the cert of a separate key.
    record_auth_key(&keyed, PeerId([1; 32]), &unheld_key(1));

    assert_eq!(network.connect(keyed.local_addr()).await?, keyed.peer_id());
    assert_eq!(
        network
            .probe_address(keyed.local_addr(), keyed.peer_id())
            .await,
        ProbeOutcome::Reachable
    );
    network.disconnect(keyed.peer_id())?;
    keyed
        .connect_with_peer_id(network.local_addr(), network.peer_id())
        .await?;

    Ok(())
}

/// The cert of a separate key names no peer. The records say which one it stands for, whoever
/// was dialed, and a dial to another peer fails before the handshake is through.
#[tokio::test]
async fn separate_key_stands_for_the_peer_that_has_it_on_record() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let (network_2, key_2) = build_network_with_auth_key(Config::default())?;
    let other = PeerId([1; 32]);
    record_auth_key(&network_1, network_2.peer_id(), &unheld_key(2));
    record_auth_key(&network_1, other, &key_2);

    let error = network_1
        .connect_with_peer_id(network_2.local_addr(), network_2.peer_id())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("instead of expected"), "{error}");
    assert_eq!(
        network_1
            .probe_address(network_2.local_addr(), network_2.peer_id())
            .await,
        ProbeOutcome::WrongIdentity
    );

    assert_eq!(network_1.connect(network_2.local_addr()).await?, other);
    assert_eq!(network_1.peers(), vec![other]);

    Ok(())
}

#[tokio::test]
async fn records_changed_later_apply_to_an_open_connection() -> Result<()> {
    use crate::types::{DisconnectReason, PeerEvent::*};

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network_with_config(Config {
        connectivity_check_interval_ms: Some(50),
        ..Default::default()
    })?;
    let network_2 = build_network()?;
    let (network_3, key_3) = build_network_with_auth_key(Config::default())?;
    let mut subscriber_1 = network_1.subscribe()?.0;
    record_auth_key(&network_1, network_3.peer_id(), &key_3);

    // Peer 2 dials in and peer 3 is dialed.
    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await?;
    assert_eq!(NewPeer(network_2.peer_id()), subscriber_1.recv().await?);
    network_1
        .connect_with_peer_id(network_3.local_addr(), network_3.peer_id())
        .await?;
    assert_eq!(NewPeer(network_3.peer_id()), subscriber_1.recv().await?);

    // Peer 2 showed the cert of its PeerId key, and now has a key on record. Then peer 3 gets
    // another key on record, like after a rotation.
    for (peer, key) in [(&network_2, unheld_key(2)), (&network_3, unheld_key(3))] {
        record_auth_key(&network_1, peer.peer_id(), &key);

        let lost = tokio::time::timeout(Duration::from_secs(5), subscriber_1.recv()).await;
        assert_eq!(
            lost.unwrap()?,
            LostPeer(peer.peer_id(), DisconnectReason::Requested)
        );
    }
    assert!(network_1.peers().is_empty());

    Ok(())
}

/// A record change drops a connection it no longer takes right away, not at the next
/// connectivity check.
#[tokio::test]
async fn records_changed_later_drop_an_open_connection_right_away() -> Result<()> {
    use crate::types::{DisconnectReason, PeerEvent::*};

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network_with_config(Config {
        connectivity_check_interval_ms: Some(60_000),
        ..Default::default()
    })?;
    let network_2 = build_network()?;
    let mut subscriber_1 = network_1.subscribe()?.0;

    network_2
        .connect_with_peer_id(network_1.local_addr(), network_1.peer_id())
        .await?;
    assert_eq!(NewPeer(network_2.peer_id()), subscriber_1.recv().await?);

    record_auth_key(&network_1, network_2.peer_id(), &unheld_key(2));
    let lost = tokio::time::timeout(Duration::from_secs(2), subscriber_1.recv()).await;
    assert_eq!(
        lost.unwrap()?,
        LostPeer(network_2.peer_id(), DisconnectReason::Requested)
    );

    Ok(())
}

/// A peer we dial whose connection a record change drops is dialed again right away, with the
/// certs the new records ask for.
#[tokio::test]
async fn records_changed_later_redial_a_dropped_peer_right_away() -> Result<()> {
    use crate::types::{DisconnectReason, PeerAffinity, PeerEvent::*, PeerInfo};

    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network_with_config(Config {
        connectivity_check_interval_ms: Some(60_000),
        ..Default::default()
    })?;
    let (network_2, key_2) = build_network_with_auth_key(Config::default())?;
    let mut subscriber_1 = network_1.subscribe()?.0;

    // Network 1 has no records yet, so peer 2 shows the cert of its PeerId key.
    network_1
        .connect_with_peer_id(network_2.local_addr(), network_2.peer_id())
        .await?;
    assert_eq!(NewPeer(network_2.peer_id()), subscriber_1.recv().await?);
    // Only now, so the first connectivity check, right at start, does not dial it as well.
    network_1.known_peers().insert(PeerInfo {
        peer_id: network_2.peer_id(),
        affinity: PeerAffinity::High,
        address: vec![network_2.local_addr().into()],
    });

    record_auth_key(&network_1, network_2.peer_id(), &key_2);
    for event in [
        LostPeer(network_2.peer_id(), DisconnectReason::Requested),
        NewPeer(network_2.peer_id()),
    ] {
        let received = tokio::time::timeout(Duration::from_secs(2), subscriber_1.recv()).await;
        assert_eq!(received.unwrap()?, event);
    }

    Ok(())
}

/// A dial by address redials in full after records change, in both directions, so it does not
/// reuse a cert the records no longer take.
#[tokio::test]
async fn dial_by_address_follows_records_added_and_removed() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (network_1, key_1) = build_network_with_auth_key(Config::default())?;
    let (network_2, key_2) = build_network_with_auth_key(Config::default())?;
    let own_1 = (network_1.peer_id(), key_1);
    let own_2 = (network_2.peer_id(), key_2);
    let set = |network: &Network, keys: &[&(PeerId, AuthPublicKey)]| {
        let keys = keys.iter().map(|&key| key.clone());
        assert!(network.known_peers().set_auth_keys(keys).is_empty());
    };

    // Each node keeps its own key on record. Then they add each other's, then remove them.
    for both in [false, true, false] {
        if both {
            set(&network_1, &[&own_1, &own_2]);
            set(&network_2, &[&own_1, &own_2]);
        } else {
            set(&network_1, &[&own_1]);
            set(&network_2, &[&own_2]);
        }
        assert_eq!(
            network_1.connect(network_2.local_addr()).await?,
            network_2.peer_id()
        );
        network_1.disconnect(network_2.peer_id())?;
    }

    Ok(())
}

/// A dial by address to a peer with no record here, which has its own separate key, falls back
/// to the cert of the peer's PeerId key.
#[tokio::test]
async fn dial_by_address_to_an_unrecorded_keyed_peer() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network_1 = build_network()?;
    let (network_2, _) = build_network_with_auth_key(Config::default())?;
    let (network_3, key_3) = build_network_with_auth_key(Config::default())?;
    // Network 1 has a key on record for peer 3 only, so it lists the scheme of separate keys.
    record_auth_key(&network_1, network_3.peer_id(), &key_3);

    assert_eq!(
        network_1.connect(network_2.local_addr()).await?,
        network_2.peer_id()
    );
    assert_eq!(
        network_1.connect(network_3.local_addr()).await?,
        network_3.peer_id()
    );

    Ok(())
}

/// Dials each way, by PeerId and by address.
async fn connect_both_ways(a: &Network, b: &Network) -> Result<()> {
    for (from, to) in [(a, b), (b, a)] {
        from.connect_with_peer_id(to.local_addr(), to.peer_id())
            .await?;
        from.disconnect(to.peer_id())?;
        assert_eq!(from.connect(to.local_addr()).await?, to.peer_id());
        from.disconnect(to.peer_id())?;
    }
    Ok(())
}

/// A node whose records don't have its own key yet, like one still catching up to the epoch
/// that recorded it, connects to a peer that has its key on record.
#[tokio::test]
async fn node_whose_records_trail_a_peer_connects_to_it() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (node, key) = build_network_with_auth_key(Config::default())?;
    assert!(node.known_peers().set_auth_keys([]).is_empty());
    let peer = build_network()?;
    record_auth_key(&peer, node.peer_id(), &key);

    connect_both_ways(&node, &peer).await
}

/// Each node lists the scheme of separate keys, for a third peer's key, but has no record of the
/// other's. The cert of the dialer's separate key is refused, and it dials again with the cert
/// of its PeerId key.
#[tokio::test]
async fn keyed_nodes_without_each_others_records_connect() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (network_1, _) = build_network_with_auth_key(Config::default())?;
    let (network_2, _) = build_network_with_auth_key(Config::default())?;
    for network in [&network_1, &network_2] {
        record_auth_key(network, PeerId([1; 32]), &unheld_key(1));
    }

    connect_both_ways(&network_1, &network_2).await
}

/// Keys given to the builder hold from the first connection. One that can't be used is skipped
/// and doesn't stop `start`.
#[tokio::test]
async fn builder_auth_keys_hold_from_the_start() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let peer = build_network()?;
    let auth_keys = [
        (peer.peer_id(), unheld_key(1)),
        (PeerId([1; 32]), unheld_key(2)),
        (PeerId([2; 32]), unheld_key(2)),
    ];
    let network = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .auth_keys(auth_keys.clone())
        .start(echo_service())?;

    peer.connect_with_peer_id(network.local_addr(), network.peer_id())
        .await
        .unwrap_err();
    assert!(network.peers().is_empty());

    // `start` only logs the skipped keys, setting the same ones again returns them.
    let skipped = network.known_peers().set_auth_keys(auth_keys);
    assert_eq!(skipped.len(), 2);
    assert!(!skipped.contains_key(&peer.peer_id()));

    Ok(())
}

/// The cert is looked up before the wire handshake, and the peer decides how long that takes. A
/// key recorded for it meanwhile still keeps the connection out.
#[tokio::test]
async fn records_changed_during_the_handshake_apply() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let network = build_network()?;
    // A bare endpoint, so it can hold back its version frame.
    let config = crate::config::EndpointConfig::random("test");
    let peer_id = config.peer_id();
    let socket = std::net::UdpSocket::bind("localhost:0")?;
    let endpoint = crate::endpoint::Endpoint::new(config, socket)?;

    let dial = tokio::spawn({
        let network = network.clone();
        let address = endpoint.local_addr();
        async move { network.connect_with_peer_id(address, peer_id).await }
    });
    let connection = endpoint.accept().await.unwrap().accept()?.await?;
    // Gives the dialer time to look the cert up first.
    tokio::time::sleep(Duration::from_millis(200)).await;
    record_auth_key(&network, peer_id, &unheld_key(1));

    let mut send_stream = connection.open_uni().await?;
    super::wire::write_version_frame(&mut send_stream, crate::types::Version::V1).await?;
    send_stream.finish()?;

    dial.await?.unwrap_err();
    assert!(network.peers().is_empty());

    Ok(())
}

/// A `PeerIdKey` node does not show its own key, takes no cert for a peer's and ignores the keys
/// on record. It still connects to a peer with a key, on the certs of their PeerId keys.
#[tokio::test]
async fn peer_id_key_authentication_takes_and_shows_no_separate_key() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let peer_id_key = Config {
        authentication: Some(crate::Authentication::PeerIdKey),
        ..Default::default()
    };
    let (rollback, rollback_key) = build_network_with_auth_key(peer_id_key)?;
    let (network, key) = build_network_with_auth_key(Config::default())?;

    rollback
        .connect_with_peer_id(network.local_addr(), network.peer_id())
        .await?;
    rollback.disconnect(network.peer_id())?;
    network
        .connect_with_peer_id(rollback.local_addr(), rollback.peer_id())
        .await?;
    rollback.disconnect(network.peer_id())?;

    // It does not use the keys it has on record, so it takes a keyed peer by its PeerId key.
    record_auth_key(&rollback, network.peer_id(), &key);
    rollback
        .connect_with_peer_id(network.local_addr(), network.peer_id())
        .await?;
    rollback.disconnect(network.peer_id())?;

    // It did not show its own key, so a peer that recorded it turns it away.
    record_auth_key(&network, rollback.peer_id(), &rollback_key);
    network
        .connect_with_peer_id(rollback.local_addr(), rollback.peer_id())
        .await
        .unwrap_err();

    Ok(())
}

fn random_auth_private_key() -> AuthPrivateKey {
    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut seed);
    AuthPrivateKey::MlDsa44(seed)
}

fn set_records(network: &Network, records: &[(PeerId, &AuthPublicKey)]) {
    let records = records
        .iter()
        .map(|(peer_id, key)| (*peer_id, (*key).clone()));
    let skipped = network.known_peers().set_auth_keys(records);
    assert!(skipped.is_empty(), "{skipped:?}");
}

/// A node switches to a new key while its peer has both its old and new key on record. A
/// connection set up with the old key lasts until the peer drops the old key, and new
/// connections use the new key from the switch on.
#[tokio::test]
async fn node_rotates_its_key_while_peers_have_both_on_record() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let quiet = Config {
        connectivity_check_interval_ms: Some(60_000),
        ..Default::default()
    };
    let (node, old_key) = build_network_with_auth_key(quiet.clone())?;
    let (peer, peer_key) = build_network_with_auth_key(quiet)?;
    let new_private_key = random_auth_private_key();
    let new_key = new_private_key.public_key();
    let (node_id, peer_id) = (node.peer_id(), peer.peer_id());

    set_records(
        &node,
        &[
            (node_id, &old_key),
            (node_id, &new_key),
            (peer_id, &peer_key),
        ],
    );
    set_records(
        &peer,
        &[
            (node_id, &old_key),
            (node_id, &new_key),
            (peer_id, &peer_key),
        ],
    );
    connect_both_ways(&node, &peer).await?;
    let mut peer_events = peer.subscribe()?.0;

    node.connect_with_peer_id(peer.local_addr(), peer_id)
        .await?;
    let connected = tokio::time::timeout(Duration::from_secs(2), peer_events.recv()).await;
    assert_eq!(connected.unwrap()?, PeerEvent::NewPeer(node_id));
    node.set_auth_private_key(Some(new_private_key));
    assert_eq!(peer.peers(), vec![node_id]);

    // New connections use the new key while both are on record.
    let other = build_network()?;
    set_records(&other, &[(node_id, &old_key), (node_id, &new_key)]);
    connect_both_ways(&node, &other).await?;

    // Only the new key is on record now, so the connection set up with the old one goes.
    set_records(&peer, &[(node_id, &new_key), (peer_id, &peer_key)]);
    let lost = tokio::time::timeout(Duration::from_secs(2), peer_events.recv()).await;
    assert_eq!(
        lost.unwrap()?,
        PeerEvent::LostPeer(node_id, crate::types::DisconnectReason::Requested)
    );

    connect_both_ways(&node, &peer).await?;
    assert_eq!(
        peer.probe_address(node.local_addr(), node_id).await,
        ProbeOutcome::Reachable
    );

    // A peer that still has only the old key turns the node away.
    set_records(&peer, &[(node_id, &old_key), (peer_id, &peer_key)]);
    node.connect_with_peer_id(peer.local_addr(), peer_id)
        .await
        .unwrap_err();
    peer.connect_with_peer_id(node.local_addr(), node_id)
        .await
        .unwrap_err();
    assert_eq!(
        peer.probe_address(node.local_addr(), node_id).await,
        ProbeOutcome::WrongIdentity
    );

    Ok(())
}

/// A node started without a separate key can get one later, and can drop it again.
#[tokio::test]
async fn node_sets_and_removes_its_key_while_running() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let node = build_network()?;
    let peer = build_network()?;
    let private_key = random_auth_private_key();
    let key = private_key.public_key();

    node.set_auth_private_key(Some(private_key));
    record_auth_key(&peer, node.peer_id(), &key);
    connect_both_ways(&node, &peer).await?;

    // Without its key, the node shows the cert of its PeerId key, which only a peer without its
    // key on record takes.
    node.set_auth_private_key(None);
    node.connect_with_peer_id(peer.local_addr(), peer.peer_id())
        .await
        .unwrap_err();
    assert!(peer.known_peers().set_auth_keys([]).is_empty());
    connect_both_ways(&node, &peer).await
}

/// A `PeerIdKey` node shows no separate key, set at start or later.
#[tokio::test]
async fn peer_id_key_authentication_ignores_a_key_set_while_running() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let node = build_network_with_config(Config {
        authentication: Some(crate::Authentication::PeerIdKey),
        ..Default::default()
    })?;
    let peer = build_network()?;
    let private_key = random_auth_private_key();
    let key = private_key.public_key();

    node.set_auth_private_key(Some(private_key));
    record_auth_key(&peer, node.peer_id(), &key);
    node.connect_with_peer_id(peer.local_addr(), peer.peer_id())
        .await
        .unwrap_err();

    Ok(())
}

/// A peer that turned the node's old key away is redialed as soon as the node switches to a key
/// the peer has on record, not when the dial backoff ends.
#[tokio::test]
async fn new_key_redials_a_peer_in_backoff_right_away() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (node, _) = build_network_with_auth_key(Config {
        connectivity_check_interval_ms: Some(100),
        connection_backoff_ms: Some(60_000),
        ..Default::default()
    })?;
    let (peer, _) = build_network_with_auth_key(Config::default())?;
    let new_private_key = random_auth_private_key();
    record_auth_key(&peer, node.peer_id(), &new_private_key.public_key());
    let mut node_events = node.subscribe()?.0;

    node.known_peers().insert(crate::types::PeerInfo {
        peer_id: peer.peer_id(),
        affinity: crate::types::PeerAffinity::High,
        address: vec![peer.local_addr().into()],
    });
    // Long enough for a connectivity check to dial the peer and fail.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(node.peers().is_empty());

    node.set_auth_private_key(Some(new_private_key));
    let connected = tokio::time::timeout(Duration::from_secs(5), node_events.recv()).await;
    assert_eq!(connected.unwrap()?, PeerEvent::NewPeer(peer.peer_id()));

    Ok(())
}

/// A dial whose separate key is turned away retries with the node's new key if the key changed
/// during the dial, not with the cert of its PeerId key.
#[tokio::test]
async fn dial_retries_with_a_key_set_during_the_dial() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let new_private_key = random_auth_private_key();
    let new_key = new_private_key.public_key();
    let (node, endpoint, dial) = dial_turned_away_during_a_key_switch(new_private_key).await?;
    set_endpoint_records(&endpoint, &[(node.peer_id(), &new_key)]);

    let connection = accept_within_seconds(&endpoint).await?.accept()?.await?;
    assert_eq!(
        connection.cert_key(),
        &crate::crypto::CertKey::Auth(new_key)
    );
    super::wire::handshake(connection).await?;
    assert_eq!(dial.await??, endpoint.peer_id());

    Ok(())
}

#[tokio::test]
async fn dial_falls_back_to_the_peer_id_key_if_the_new_key_is_turned_away() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (node, endpoint, dial) =
        dial_turned_away_during_a_key_switch(random_auth_private_key()).await?;
    // A record for another peer only, so the endpoint turns the new key away too but takes the
    // node's PeerId cert.
    let other_key = unheld_key(1);
    set_endpoint_records(&endpoint, &[(PeerId([1; 32]), &other_key)]);

    accept_within_seconds(&endpoint)
        .await?
        .accept()?
        .await
        .unwrap_err();
    let connection = accept_within_seconds(&endpoint).await?.accept()?.await?;
    assert_eq!(connection.peer_id(), node.peer_id());
    assert!(matches!(
        connection.cert_key(),
        crate::crypto::CertKey::PeerId(_)
    ));
    super::wire::handshake(connection).await?;
    assert_eq!(dial.await??, endpoint.peer_id());

    Ok(())
}

/// Starts a dial from a node to a bare endpoint, which takes the node's key, then switches the
/// node to `new_private_key` and turns the first connection away as if it had no record of the
/// old key.
async fn dial_turned_away_during_a_key_switch(
    new_private_key: AuthPrivateKey,
) -> Result<(
    Network,
    crate::endpoint::Endpoint,
    tokio::task::JoinHandle<Result<PeerId>>,
)> {
    let (node, old_key) = build_network_with_auth_key(Config::default())?;
    // A bare endpoint, so it can hold back the wire handshake and choose when to turn the node
    // away.
    let config = crate::config::EndpointConfig::random("test");
    let socket = std::net::UdpSocket::bind("localhost:0")?;
    let endpoint = crate::endpoint::Endpoint::new(config, socket)?;
    set_endpoint_records(&endpoint, &[(node.peer_id(), &old_key)]);

    let dial = tokio::spawn({
        let node = node.clone();
        let address = endpoint.local_addr();
        let peer_id = endpoint.peer_id();
        async move { node.connect_with_peer_id(address, peer_id).await }
    });
    let connection = endpoint.accept().await.unwrap().accept()?.await?;
    assert_eq!(
        connection.cert_key(),
        &crate::crypto::CertKey::Auth(old_key)
    );
    node.set_auth_private_key(Some(new_private_key));
    connection.close_for_no_record_for_key();

    Ok((node, endpoint, dial))
}

/// A background dial that fails after the node switched keys is redialed right away, not after
/// the dial backoff.
#[tokio::test]
async fn dial_running_during_a_key_switch_is_redialed_right_away() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let (node, old_key) = build_network_with_auth_key(Config {
        connectivity_check_interval_ms: Some(60_000),
        connection_backoff_ms: Some(60_000),
        ..Default::default()
    })?;
    let new_private_key = random_auth_private_key();
    let new_key = new_private_key.public_key();
    let config = crate::config::EndpointConfig::random("test");
    let socket = std::net::UdpSocket::bind("localhost:0")?;
    let endpoint = crate::endpoint::Endpoint::new(config, socket)?;
    set_endpoint_records(&endpoint, &[(node.peer_id(), &old_key)]);
    let mut node_events = node.subscribe()?.0;

    node.known_peers().insert(crate::types::PeerInfo {
        peer_id: endpoint.peer_id(),
        affinity: crate::types::PeerAffinity::High,
        address: vec![endpoint.local_addr().into()],
    });
    // A records change starts a connectivity check, which dials the endpoint.
    set_records(
        &node,
        &[
            (node.peer_id(), &old_key),
            (PeerId([1; 32]), &unheld_key(1)),
        ],
    );
    let connection = accept_within_seconds(&endpoint).await?.accept()?.await?;

    node.set_auth_private_key(Some(new_private_key));
    set_endpoint_records(&endpoint, &[(node.peer_id(), &new_key)]);
    connection.close();

    let connection = accept_within_seconds(&endpoint).await?.accept()?.await?;
    assert_eq!(
        connection.cert_key(),
        &crate::crypto::CertKey::Auth(new_key)
    );
    super::wire::handshake(connection).await?;
    let connected = tokio::time::timeout(Duration::from_secs(5), node_events.recv()).await;
    assert_eq!(connected.unwrap()?, PeerEvent::NewPeer(endpoint.peer_id()));

    Ok(())
}

async fn accept_within_seconds(
    endpoint: &crate::endpoint::Endpoint,
) -> Result<crate::endpoint::Incoming> {
    let incoming = tokio::time::timeout(Duration::from_secs(5), endpoint.accept()).await?;
    Ok(incoming.unwrap())
}

fn set_endpoint_records(
    endpoint: &crate::endpoint::Endpoint,
    records: &[(PeerId, &AuthPublicKey)],
) {
    let records = records
        .iter()
        .map(|(peer_id, key)| (*peer_id, (*key).clone()));
    let skipped = endpoint.known_peers().set_auth_keys(records);
    assert!(skipped.is_empty(), "{skipped:?}");
}

/// rustls lowercases the server name a peer dials, so a node whose server name has capitals
/// still shows the cert of its separate key.
#[tokio::test]
async fn separate_key_is_shown_under_a_server_name_with_capitals() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let build = |private_key: &AuthPrivateKey| {
        Network::bind("localhost:0")
            .random_private_key()
            .auth_private_key(private_key.clone())
            .server_name("Test")
            .alternate_server_name("Alternate")
            .start(echo_service())
    };
    let (key_1, key_2) = (random_auth_private_key(), random_auth_private_key());
    let (network_1, network_2) = (build(&key_1)?, build(&key_2)?);
    let (public_1, public_2) = (key_1.public_key(), key_2.public_key());
    let records = [
        (network_1.peer_id(), &public_1),
        (network_2.peer_id(), &public_2),
    ];
    set_records(&network_1, &records);
    set_records(&network_2, &records);

    connect_both_ways(&network_1, &network_2).await
}

fn build_network_with_config(config: Config) -> Result<Network> {
    let network = Network::bind("localhost:0")
        .random_private_key()
        .server_name("test")
        .config(config)
        .start(echo_service())?;

    trace!(
        address =% network.local_addr(),
        peer_id =% network.peer_id(),
        "starting network"
    );

    Ok(network)
}

#[tokio::test]
async fn server_max_request_frame_size_rejects_large_requests() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let server = build_network_with_config(Config {
        max_request_frame_size: Some(128),
        ..Default::default()
    })?;
    let client = build_network()?;

    let peer = client.connect(server.local_addr()).await?;

    // Request body within the server's request limit succeeds.
    let small = vec![0u8; 32];
    let response = client.rpc(peer, Request::new(small.clone().into())).await?;
    assert_eq!(response.into_body().as_ref(), small.as_slice());

    // Request body exceeding the server's request limit is rejected by the server,
    // and the client sees the RPC fail.
    let big = vec![0u8; 4096];
    client
        .rpc(peer, Request::new(big.into()))
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn client_max_response_frame_size_rejects_large_responses() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let server = build_network()?;
    let client = build_network_with_config(Config {
        max_response_frame_size: Some(128),
        ..Default::default()
    })?;

    let peer = client.connect(server.local_addr()).await?;

    // Response body within the client's response limit succeeds.
    let small = vec![0u8; 32];
    let response = client.rpc(peer, Request::new(small.clone().into())).await?;
    assert_eq!(response.into_body().as_ref(), small.as_slice());

    // The echoed response exceeds the client's response limit. The request itself
    // is still within the (default) request limit, so it leaves the client and the
    // server processes it; the failure happens when the client tries to decode the
    // response.
    let big = vec![0u8; 4096];
    client
        .rpc(peer, Request::new(big.into()))
        .await
        .unwrap_err();

    Ok(())
}

#[tokio::test]
async fn max_frame_size_falls_back_for_both_directions() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    // Setting only the legacy `max_frame_size` should constrain both directions,
    // matching pre-existing behavior.
    let server = build_network_with_config(Config {
        max_frame_size: Some(128),
        ..Default::default()
    })?;
    let client = build_network()?;

    let peer = client.connect(server.local_addr()).await?;

    let small = vec![0u8; 32];
    let response = client.rpc(peer, Request::new(small.clone().into())).await?;
    assert_eq!(response.into_body().as_ref(), small.as_slice());

    let big = vec![0u8; 4096];
    client
        .rpc(peer, Request::new(big.into()))
        .await
        .unwrap_err();

    Ok(())
}

/// A hybrid ClientHello takes two Initial packets, so Retry sees a split first flight here too.
#[tokio::test]
async fn hybrid_and_classical_key_exchange_interoperate() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let build = |key_exchange| {
        build_network_with_config(Config {
            key_exchange: Some(key_exchange),
            ..Default::default()
        })
    };
    let msg = b"Oathbringer";

    for (dialer, listener) in [
        (KeyExchange::Hybrid, KeyExchange::Hybrid),
        (KeyExchange::Hybrid, KeyExchange::Classical),
        (KeyExchange::Classical, KeyExchange::Hybrid),
    ] {
        let dialer = build(dialer)?;
        let listener = build(listener)?;

        let peer = dialer
            .connect_with_peer_id(listener.local_addr(), listener.peer_id())
            .await?;
        let response = dialer.rpc(peer, Request::new(msg.as_ref().into())).await?;
        assert_eq!(response.into_body(), msg.as_ref());
    }

    Ok(())
}

/// TLS sessions don't resume, so the classical peer's group doesn't carry over to the second dial.
#[tokio::test]
async fn hybrid_dialer_reaches_a_hybrid_peer_after_a_classical_one() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let build = |key_exchange| {
        build_network_with_config(Config {
            key_exchange: Some(key_exchange),
            ..Default::default()
        })
    };
    let msg = b"Oathbringer";

    let dialer = build(KeyExchange::Hybrid)?;
    for listener in [KeyExchange::Classical, KeyExchange::Hybrid] {
        let listener = build(listener)?;

        let peer = dialer.connect(listener.local_addr()).await?;
        let response = dialer.rpc(peer, Request::new(msg.as_ref().into())).await?;
        assert_eq!(response.into_body(), msg.as_ref());
    }

    Ok(())
}

/// A dual-stack listener sees an IPv4 loopback dialer as `::ffff:127.0.0.1`, which the limiter
/// does not exempt, so this takes the two-packet ClientHello through it. It checks token
/// accounting only, not loss or path MTU.
#[cfg(any(target_os = "linux", target_os = "macos"))] // `[::]` is dual-stack by default here
#[tokio::test]
async fn hybrid_dial_costs_one_rate_limit_token() -> Result<()> {
    let _guard = crate::init_tracing_for_testing();

    let build = |addr: &str| {
        Network::bind(addr)
            .random_private_key()
            .server_name("test")
            .config(Config {
                key_exchange: Some(KeyExchange::Hybrid),
                inbound_connection_rate_limit_per_ip: Some(1),
                inbound_connection_rate_limit_burst_per_ip: Some(2),
                ..Default::default()
            })
            .start(echo_service())
    };
    let Ok(listener) = build("[::]:0") else {
        eprintln!("skipped: no IPv6 on this host");
        return Ok(());
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], listener.local_addr().port()));
    let dial = || async {
        let dialer = build("127.0.0.1:0")?;
        let connect = dialer.connect_with_peer_id(addr, listener.peer_id());
        Ok::<_, crate::Error>(tokio::time::timeout(Duration::from_millis(500), connect).await)
    };

    // Two tokens pay for two dials. If each Initial packet took one, the second would stall.
    let start = std::time::Instant::now();
    assert!(matches!(dial().await?, Ok(Ok(_))));
    assert!(matches!(dial().await?, Ok(Ok(_))));
    // The bucket is empty now, so the limiter did not treat this dialer as loopback.
    let third = dial().await?;
    // One token comes back per second, so a slower run cannot tell.
    if start.elapsed() < Duration::from_secs(1) {
        assert!(third.is_err());
    }

    Ok(())
}
