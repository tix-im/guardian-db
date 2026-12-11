//! The driver's connection to a peer.

use super::clock::{ClockTrack, Probe, now_ns};
use super::peer::Peer;
use super::protocol::{Empty, Request, TimeReply, decode_reply};
use crate::Result;
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Allowance for a reply beyond the time the request itself may take.
const REPLY_GRACE: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub enum Link {
    Local(Arc<Peer>),
    /// Control address of a `p2p serve` process.
    Remote(SocketAddr),
}

impl Link {
    /// Performs a request that may legitimately take `expected` time. Every call has its
    /// own connection, so a slow one never blocks another.
    pub async fn call<T>(&self, request: Request, expected: Duration) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        let limit = expected + REPLY_GRACE;
        let exchange = async {
            match self {
                Self::Local(peer) => decode_reply(&peer.handle(request).await),
                Self::Remote(addr) => Connection::open(*addr).await?.call(&request).await,
            }
        };
        match timeout(limit, exchange).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(error)) => Err(format!("{self}: {error}").into()),
            Err(_) => Err(format!("{self}: no reply within {limit:?}").into()),
        }
    }

    /// For requests that are answered immediately.
    pub async fn ask<T>(&self, request: Request) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        self.call(request, Duration::ZERO).await
    }

    /// Stops the peer: the node of a local one, the process of a remote one.
    pub async fn shutdown(&self) {
        match self {
            Self::Local(peer) => peer.stop().await,
            Self::Remote(_) => {
                if let Err(error) = self.ask::<Empty>(Request::Shutdown).await {
                    eprintln!("warning: shutdown: {error}");
                }
            }
        }
    }
}

impl std::fmt::Display for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => f.write_str("local peer"),
            Self::Remote(addr) => write!(f, "peer {addr}"),
        }
    }
}

struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    line: String,
}

impl Connection {
    async fn open(addr: SocketAddr) -> Result<Self> {
        let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| "timed out connecting to the control socket")?
            .map_err(|e| format!("cannot connect to the control socket: {e}"))?;
        // Nagle would hold back clock probes.
        stream.set_nodelay(true)?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            line: String::new(),
        })
    }

    async fn call<T>(&mut self, request: &Request) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        let mut encoded = serde_json::to_string(request)?;
        encoded.push('\n');
        self.writer.write_all(encoded.as_bytes()).await?;
        self.line.clear();
        if self.reader.read_line(&mut self.line).await? == 0 {
            return Err("the peer closed the control connection".into());
        }
        decode_reply(self.line.trim_end())
    }

    async fn probe(&mut self) -> Result<Probe> {
        let sent_ns = now_ns();
        let reply: TimeReply = self.call(&Request::Time).await?;
        Ok(Probe {
            sent_ns,
            peer_ns: reply.now_ns,
            received_ns: now_ns(),
        })
    }
}

const PROBES_PER_BURST: usize = 16;
const BURST_PERIOD: Duration = Duration::from_secs(1);

/// Tracks the clock of one peer in the background until stopped.
pub struct ClockSampler {
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<ClockTrack>>,
}

impl ClockSampler {
    /// Takes the first burst before returning.
    pub async fn start(link: &Link) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let Link::Remote(addr) = link else {
            return Ok(Self { stop, task: None });
        };
        let addr = *addr;
        let mut connection = Connection::open(addr)
            .await
            .map_err(|e| format!("{link}: {e}"))?;
        let mut track = ClockTrack::default();
        track.add_burst(&burst(&mut connection).await?);

        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            let mut connection = Some(connection);
            loop {
                let last = stopped.load(Ordering::Relaxed);
                if connection.is_none() {
                    connection = Connection::open(addr).await.ok();
                }
                if let Some(open) = &mut connection {
                    // A lost burst costs some drift correction, not the run.
                    match timeout(CONNECT_TIMEOUT, burst(open)).await {
                        Ok(Ok(probes)) => track.add_burst(&probes),
                        _ => connection = None,
                    }
                }
                // One more burst after the stop signal brackets the last timestamps.
                if last {
                    return track;
                }
                tokio::time::sleep(BURST_PERIOD).await;
            }
        });
        Ok(Self {
            stop,
            task: Some(task),
        })
    }

    pub async fn finish(self) -> Result<ClockTrack> {
        self.stop.store(true, Ordering::Relaxed);
        match self.task {
            Some(task) => Ok(task.await?),
            None => Ok(ClockTrack::shared()),
        }
    }
}

async fn burst(connection: &mut Connection) -> Result<Vec<Probe>> {
    let mut probes = Vec::with_capacity(PROBES_PER_BURST);
    for _ in 0..PROBES_PER_BURST {
        probes.push(connection.probe().await?);
    }
    Ok(probes)
}
