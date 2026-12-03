use futures_util::{StreamExt, SinkExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

type Tx = mpsc::UnboundedSender<Message>;
type PeerMap = Arc<Mutex<HashMap<std::net::SocketAddr, Tx>>>;

#[tokio::main]
async fn main() {
    let addr = "127.0.0.1:9001";
    let listener = TcpListener::bind(addr).await.expect("Failed to bind");
    println!("Chat relay server running on: ws://{}", addr);

    let state = PeerMap::new(Mutex::new(HashMap::new()));

    while let Ok((stream, addr)) = listener.accept().await {
        tokio::spawn(handle_connection(state.clone(), stream, addr));
    }
}

async fn handle_connection(peer_map: PeerMap, raw_stream: TcpStream, addr: std::net::SocketAddr) {
    println!("Incoming TCP connection from: {}", addr);

    let ws_stream = tokio_tungstenite::accept_async(raw_stream)
        .await
        .expect("Error during the websocket handshake occurred");
    println!("WebSocket connection established: {}", addr);

    let (tx, mut rx) = mpsc::unbounded_channel();
    peer_map.lock().unwrap().insert(addr, tx);

    let (mut outgoing, mut incoming) = ws_stream.split();

    let broadcast_incoming = incoming.for_each(|msg| {
        if let Ok(msg) = msg {
            if msg.is_text() {
                let peers = peer_map.lock().unwrap();
                for (peer_addr, recp) in peers.iter() {
                    // Send to everyone, including sender (so they know it was received)
                    let _ = recp.send(msg.clone());
                }
            }
        }
        futures_util::future::ready(())
    });

    let receive_from_others = async move {
        while let Some(msg) = rx.recv().await {
            let _ = outgoing.send(msg).await;
        }
    };

    tokio::select! {
        _ = broadcast_incoming => {}
        _ = receive_from_others => {}
    }

    println!("{} disconnected", &addr);
    peer_map.lock().unwrap().remove(&addr);
}
