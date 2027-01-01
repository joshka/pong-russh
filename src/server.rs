use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use color_eyre::{
    eyre::{Context, OptionExt},
    Result,
};
use ratatui::Terminal;
use russh::{
    keys::{
        ssh_key::{Algorithm, LineEnding},
        PrivateKey,
    },
    server::{Auth, ChannelOpenHandle, Config, Handler, Msg, Server, Session, VerifiedPublicKey},
    Channel, ChannelId, Pty,
};
use tokio::{sync::Mutex, time::sleep};
use tracing::{info, instrument};

use crate::{backend::SshBackend, game::Game};

pub type SshTerminal = Terminal<SshBackend>;

#[derive(Debug, Clone)]
pub struct AppServer {
    client_counter: usize,
    game: Arc<Mutex<Game>>,
    terminals: Arc<Mutex<HashMap<usize, SshTerminal>>>,
    key: PrivateKey,
}

impl AppServer {
    pub fn new() -> Result<Self> {
        let key = load_or_generate_key()?;
        Ok(Self {
            client_counter: 0,
            game: Arc::new(Mutex::new(Game::new())),
            terminals: Arc::new(Mutex::new(HashMap::new())),
            key,
        })
    }

    pub async fn run(&mut self) -> Result<()> {
        let game = self.game.clone();
        let terminals = self.terminals.clone();
        tokio::spawn(async move {
            loop {
                sleep(tokio::time::Duration::from_millis(16)).await;
                game.lock().await.update();
                for terminal in terminals.lock().await.values_mut() {
                    game.lock().await.draw(terminal).unwrap();
                }
            }
        });

        let mut config = Config::default();
        config.inactivity_timeout = Some(Duration::from_secs(3600));
        config.auth_rejection_time = Duration::from_secs(3);
        config.auth_rejection_time_initial = Some(Duration::from_secs(0));
        config.keys = vec![self.key.clone()];
        let config = Arc::new(config);

        let addr = Ipv4Addr::UNSPECIFIED;
        let port = 2222;
        info!("Listening on {}:{}", addr, port);
        self.run_on_address(config, (addr, port)).await?;
        Ok(())
    }
}

fn load_or_generate_key() -> Result<PrivateKey> {
    let path = dirs::config_local_dir()
        .ok_or_eyre("Failed to get config local dir")?
        .join("pong_russh")
        .join("host_key");
    let key = if path.exists() {
        info!("Loading host key from {}", path.display());
        PrivateKey::read_openssh_file(&path).wrap_err("Failed to read host key from file")?
    } else {
        info!(
            "Host key not found at {}. Generating new host key",
            path.display()
        );
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .wrap_err("Failed to generate host key")?;
        std::fs::create_dir_all(path.parent().unwrap())
            .wrap_err("Failed to create directory for host key")?;
        key.write_openssh_file(&path, LineEnding::LF)
            .wrap_err("Failed to write host key to file")?;
        key
    };
    Ok(key)
}

impl Server for AppServer {
    type Handler = AppHandler;
    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> AppHandler {
        self.client_counter += 1;
        info!("New client connected: {}", self.client_counter);
        AppHandler::new(
            self.client_counter,
            self.game.clone(),
            self.terminals.clone(),
        )
    }
}

#[derive(Debug)]
pub struct AppHandler {
    pub client_id: usize,
    pub game: Arc<Mutex<Game>>,
    pub terminals: Arc<Mutex<HashMap<usize, SshTerminal>>>,
}

impl AppHandler {
    pub fn new(
        id: usize,
        game: Arc<Mutex<Game>>,
        terminals: Arc<Mutex<HashMap<usize, SshTerminal>>>,
    ) -> Self {
        Self {
            client_id: id,
            game,
            terminals,
        }
    }

    /// Frees the player's paddle and stops drawing to their terminal.
    async fn leave_game(&self) {
        self.terminals.lock().await.remove(&self.client_id);
        self.game.lock().await.disconnect_player(self.client_id);
    }
}

impl Handler for AppHandler {
    type Error = color_eyre::Report;

    #[instrument(skip(self, _public_key), err)]
    async fn auth_publickey(
        &mut self,
        _user: &str,
        _public_key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        info!(client_id = ?self.client_id, "Authenticating client");
        Ok(Auth::Accept)
    }

    #[instrument(skip(self, reply, _session), err)]
    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        info!(client_id = ?self.client_id, "Opening session");
        let mut game = self.game.lock().await;
        game.connect_player(self.client_id)?;
        reply.accept().await;
        Ok(())
    }

    #[instrument(skip(self, _session), err)]
    async fn channel_close(
        &mut self,
        _channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        info!(client_id = ?self.client_id, "Closing session");
        self.leave_game().await;
        Ok(())
    }

    async fn data(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match data {
            // Pressing 'q' closes the connection.
            // russh doesn't call `channel_close` for a channel the server closes, so leave here.
            b"q" => {
                self.leave_game().await;
                let _ = session.close(channel_id);
            }
            // Pressing 'c' resets the counter for the app.
            // Every client sees the counter reset.
            b"w" => self.game.lock().await.move_up(self.client_id),
            b"s" => self.game.lock().await.move_down(self.client_id),
            _ => {}
        }

        Ok(())
    }

    #[instrument(skip(self, _modes, session), err)]
    async fn pty_request(
        &mut self,
        channel_id: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        info!(client_id = ?self.client_id, "Creating terminal");
        let terminal = Terminal::new(SshBackend::new(
            channel_id,
            session.handle(),
            col_width,
            row_height,
            pix_width,
            pix_height,
        ))?;
        let mut terminals = self.terminals.lock().await;
        terminals.insert(self.client_id, terminal);

        Ok(())
    }

    /// The client's pseudo-terminal window size has changed.
    #[instrument(skip(self, session), err)]
    async fn window_change_request(
        &mut self,
        channel_id: ChannelId,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        info!(client_id = ?self.client_id, "Resizing terminal");
        let terminal = Terminal::new(SshBackend::new(
            channel_id,
            session.handle(),
            col_width,
            row_height,
            pix_width,
            pix_height,
        ))?;
        let mut terminals = self.terminals.lock().await;
        terminals.insert(self.client_id, terminal);

        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use russh::{
        client,
        keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate},
        server,
    };

    use super::*;

    struct TestClient;

    impl client::Handler for TestClient {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _key: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn test_auth() {
        let mut app = AppServer::new().unwrap();
        let mut config = Config::default();
        config.keys = vec![app.key.clone()];
        let config = Arc::new(config);
        let handler = app.new_client(None);
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            server::run_stream(config, server_stream, handler)
                .await
                .unwrap()
                .await
        });

        let mut client = client::connect_stream(Default::default(), client_stream, TestClient)
            .await
            .unwrap();
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), None);
        let result = client.authenticate_publickey("test", key).await.unwrap();
        assert!(result.success());
    }
}
