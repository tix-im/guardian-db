//! `p2p serve`: one node, controlled over TCP.
//!
//! The control socket is unauthenticated. It is meant for a benchmark network, not for
//! an address others can reach.

use super::peer::Peer;
use super::protocol::{Empty, Request, encode_reply};
use crate::common::node::{BenchNode, NodeOptions};
use crate::envelope::write_atomic;
use crate::{Context, Result};
use clap::Args;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// UDP port of the node (0 picks a free one).
    #[arg(long, value_name = "UDP-PORT")]
    pub port: u16,
    /// Where to listen for the driver (port 0 picks a free one, see the ready file).
    #[arg(long, value_name = "IP:PORT")]
    pub control: SocketAddr,
    /// Data-plane address the other peers should dial [default: the control IP].
    #[arg(long, value_name = "IP")]
    pub advertise: Option<IpAddr>,
    /// Written once the node and the control socket are up.
    #[arg(long, value_name = "FILE")]
    pub ready_file: PathBuf,
}

pub async fn run(context: &Context, args: &ServeArgs) -> Result<()> {
    let advertise = args.advertise.unwrap_or(args.control.ip());
    if advertise.is_unspecified() {
        return Err(
            "--control listens on all addresses: pass the one to dial as --advertise".into(),
        );
    }
    // A file left by an earlier process would announce this one before it is up.
    let _ = std::fs::remove_file(&args.ready_file);

    let node = BenchNode::with_options(NodeOptions {
        port: args.port,
        data_dir: Some(context.run_dir()?.join("node")),
    })
    .await?;
    let peer = Arc::new(Peer::new(node, Some(advertise)));
    let listener = TcpListener::bind(args.control)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", args.control))?;
    let control = listener.local_addr()?;

    let hello = peer.hello().await?;
    let ready = json!({
        "node_id": hello.node_id,
        "addrs": hello.addrs,
        "control": control,
        "pid": hello.pid,
    });
    write_atomic(&args.ready_file, format!("{ready}\n").as_bytes())?;
    eprintln!(
        "serving node {} on {:?}, control {control}",
        hello.node_id, hello.addrs
    );

    let shutdown = Arc::new(Notify::new());
    let accept = async {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(serve_connection(stream, peer.clone(), shutdown.clone()));
                }
                Err(error) => {
                    eprintln!("warning: accept: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    };
    tokio::select! {
        () = accept => {}
        () = shutdown.notified() => {}
        () = termination_signal() => {}
    }
    peer.stop().await;
    Ok(())
}

async fn serve_connection(stream: TcpStream, peer: Arc<Peer>, shutdown: Arc<Notify>) {
    let _ = stream.set_nodelay(true);
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request = serde_json::from_str::<Request>(&line);
        let stop = matches!(request, Ok(Request::Shutdown));
        let mut reply = match request {
            Ok(request) => peer.handle(request).await,
            Err(error) => encode_reply::<Empty>(Err(format!("bad request: {error}").into())),
        };
        reply.push('\n');
        let sent = writer.write_all(reply.as_bytes()).await;
        if stop {
            // `notify_one` leaves a permit, so this cannot be missed.
            shutdown.notify_one();
        }
        if stop || sent.is_err() {
            break;
        }
    }
}

#[cfg(unix)]
async fn termination_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut terminate), Ok(mut interrupt)) => {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        }
        _ => std::future::pending().await,
    }
}

#[cfg(not(unix))]
async fn termination_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending().await
    }
}
