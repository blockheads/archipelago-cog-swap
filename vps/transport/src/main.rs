//! Public transport for the Linux controller. One private, half-closed Unix
//! stream per iroh request. No desktop, engine, archive reader or file API.
use iroh::{
    endpoint::{presets, Connection, RelayMode},
    protocol::{AcceptError, ProtocolHandler, Router},
    Endpoint, SecretKey,
};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::Semaphore,
};

#[derive(Debug, Clone)]
struct Handler {
    socket: PathBuf,
    capacity: Arc<Semaphore>,
    game: bool,
}

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
                continue;
            };
            let socket = self.socket.clone();
            let game = self.game;
            tokio::spawn(async move {
                let _permit = permit;
                let forward = async {
                    let mut local = UnixStream::connect(socket).await?;
                    let (mut read, mut write) = local.split();
                    let upload = async {
                        tokio::io::copy(&mut recv, &mut write).await?;
                        write.shutdown().await
                    };
                    let download = async {
                        tokio::io::copy(&mut read, &mut send).await?;
                        let _ = send.finish();
                        Ok::<_, std::io::Error>(())
                    };
                    // An early rejection can arrive before a large upload is done.
                    tokio::pin!(download);
                    tokio::select! {
                        _ = upload => download.await,
                        result = &mut download => result,
                    }
                };
                if game {
                    // The controller bounds the authentication handshake. A
                    // live game can last longer than a management transfer.
                    let _ = forward.await;
                } else {
                    let _ = tokio::time::timeout(Duration::from_secs(1800), forward).await;
                }
            });
        }
        Ok(())
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let socket = PathBuf::from(args.next().ok_or("Run via dedicated.py")?);
    let key: [u8; 32] = std::fs::read(args.next().ok_or("Missing key")?)?
        .try_into()
        .map_err(|_| "Invalid identity")?;
    let mut builder = Endpoint::builder(presets::N0).secret_key(SecretKey::from_bytes(&key));
    if let Some(addr) = args.next() {
        builder = builder
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind_addr(addr.to_string_lossy().parse::<SocketAddr>()?)?;
    }
    let endpoint = builder.bind().await?;
    let id = endpoint.id();
    let game_socket = socket.with_file_name("game");
    let mut router = Router::builder(endpoint).accept(
        b"acs/dedicated/1",
        Handler {
            socket,
            capacity: Arc::new(Semaphore::new(16)),
            game: false,
        },
    );
    if game_socket.exists() {
        router = router.accept(
            b"acs/dedicated/game/1",
            Handler {
                socket: game_socket,
                capacity: Arc::new(Semaphore::new(64)),
                game: true,
            },
        );
    }
    let router = router.spawn();
    println!("{id}");
    // EOF also terminates this relay if its controller is killed.
    let _ = tokio::io::stdin().read_u8().await;
    router.shutdown().await?;
    Ok(())
}
