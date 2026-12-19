//! A loopback SOCKS5 server for private-mode tests. It never resolves a name:
//! each `host:port` it may be asked for has to be routed explicitly, and every
//! request is recorded. Stopping it drops all tunnels, like Tor going away.

#![allow(dead_code)] // each test binary uses a different part

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

/// One CONNECT the stub received.
#[derive(Debug, Clone)]
pub struct Request {
    pub methods: Vec<u8>,
    pub user: Option<String>,
    pub atyp: u8,
    pub host: String,
    pub port: u16,
}

#[derive(Default)]
struct State {
    routes: Mutex<HashMap<(String, u16), SocketAddr>>,
    requests: Mutex<Vec<Request>>,
    delay: Mutex<Duration>,
}

pub struct SocksStub {
    pub addr: SocketAddr,
    state: Arc<State>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl SocksStub {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State::default());
        let task = tokio::spawn(accept(listener, Arc::clone(&state)));
        Self {
            addr,
            state,
            task: Mutex::new(Some(task)),
        }
    }

    pub fn route(&self, host: &str, port: u16, target: SocketAddr) {
        self.state
            .routes
            .lock()
            .unwrap()
            .insert((host.to_string(), port), target);
    }

    /// Delay every byte by `delay` in each direction.
    pub fn set_delay(&self, delay: Duration) {
        *self.state.delay.lock().unwrap() = delay;
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.requests.lock().unwrap().clone()
    }

    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    pub async fn restart(&self) {
        let listener = TcpListener::bind(self.addr).await.expect("rebind stub");
        let task = tokio::spawn(accept(listener, Arc::clone(&self.state)));
        *self.task.lock().unwrap() = Some(task);
    }
}

async fn accept(listener: TcpListener, state: Arc<State>) {
    let mut tunnels = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        let state = Arc::clone(&state);
        tunnels.spawn(async move {
            let _ = serve(stream, state).await;
        });
    }
}

async fn serve(mut client: TcpStream, state: Arc<State>) -> std::io::Result<()> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    let mut methods = vec![0u8; usize::from(head[1])];
    client.read_exact(&mut methods).await?;
    let mut user = None;
    if methods.contains(&2) {
        client.write_all(&[5, 2]).await?;
        client.read_exact(&mut head).await?;
        let mut name = vec![0u8; usize::from(head[1])];
        client.read_exact(&mut name).await?;
        let mut password = vec![0u8; usize::from(client.read_u8().await?)];
        client.read_exact(&mut password).await?;
        user = Some(String::from_utf8_lossy(&name).into_owned());
        client.write_all(&[1, 0]).await?;
    } else {
        client.write_all(&[5, 0]).await?;
    }
    let mut request = [0u8; 4];
    client.read_exact(&mut request).await?;
    let atyp = request[3];
    let host = match atyp {
        1 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            std::net::Ipv4Addr::from(ip).to_string()
        }
        4 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await?;
            std::net::Ipv6Addr::from(ip).to_string()
        }
        _ => {
            let mut name = vec![0u8; usize::from(client.read_u8().await?)];
            client.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
    };
    let port = client.read_u16().await?;
    state.requests.lock().unwrap().push(Request {
        methods,
        user,
        atyp,
        host: host.clone(),
        port,
    });
    let target = state.routes.lock().unwrap().get(&(host, port)).copied();
    let upstream = match target {
        Some(target) => TcpStream::connect(target).await.ok(),
        None => None,
    };
    let Some(upstream) = upstream else {
        client.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    };
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    let delay = *state.delay.lock().unwrap();
    let (client_read, client_write) = client.into_split();
    let (upstream_read, upstream_write) = upstream.into_split();
    tokio::select! {
        _ = pipe(client_read, upstream_write, delay) => {}
        _ = pipe(upstream_read, client_write, delay) => {}
    }
    Ok(())
}

/// Copy with a fixed latency that does not limit throughput.
async fn pipe(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, delay: Duration) {
    let (queue, mut delayed) = mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    let read = async move {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(len @ 1..) = from.read(&mut buf).await {
            let due = tokio::time::Instant::now() + delay;
            if queue.send((due, buf[..len].to_vec())).is_err() {
                break;
            }
        }
    };
    let write = async move {
        while let Some((due, chunk)) = delayed.recv().await {
            tokio::time::sleep_until(due).await;
            if to.write_all(&chunk).await.is_err() {
                break;
            }
        }
    };
    tokio::join!(read, write);
}
