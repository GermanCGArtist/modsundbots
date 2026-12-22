//! Keeps a bot in the game: joins again after the connection to the server was lost.

use crate::worker::{BotEvent, BotIdentity, BotRunConfig, run_bot_for};
use anyhow::Result;
use std::future::Future;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Returns a login that is still valid, refreshing its token if needed.
pub type IdentityRefresh =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<BotIdentity>> + Send>> + Send + Sync>;

/// A connection that lasted this long starts the waiting times over.
const HEALTHY: Duration = Duration::from_secs(120);
/// Failed token refreshes in a row after which the login itself is taken to be broken.
const MAX_REFRESH_FAILURES: u32 = 10;

fn backoff_secs(attempt: u32) -> u64 {
    if cfg!(test) {
        return 0;
    }
    (5u64 << attempt.saturating_sub(1).min(4)).min(60)
}

/// Whether joining again can help: the connection broke, or the server went down or restarted. Bans,
/// a full whitelist, a login from another place and protocol errors are final.
fn is_connection_lost(err: &anyhow::Error) -> bool {
    let io_lost = err.chain().any(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| !matches!(e.kind(), ErrorKind::InvalidData | ErrorKind::InvalidInput))
            || e.downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_request())
    });
    if io_lost {
        return true;
    }
    let msg = format!("{err:#}").to_lowercase();
    if msg.starts_with("server closed connection") {
        return true;
    }
    if msg.starts_with("mojang sessionserver rejected join (") {
        return msg.contains("join (5") || msg.contains("join (429");
    }
    // The secret was replaced or the bot removed; only a new pairing file helps.
    if msg.contains("bot login refused: ") {
        return false;
    }
    let kicked = [
        "play disconnect:",
        "login rejected:",
        "configuration rejected:",
    ]
    .iter()
    .any(|p| msg.starts_with(p));
    kicked
        && [
            "server_shutdown",
            "server closed",
            "restart",
            "disconnect.timeout",
            "timed out",
            "throttled",
            "still starting",
            "bot slots are taken",
        ]
        .iter()
        .any(|p| msg.contains(p))
}

/// Runs the bot until it is stopped, finishes, or fails for a reason that joining again cannot fix. Only a
/// bot that was in the game once is reconnected, so a wrong address still fails at once.
pub(crate) async fn run_with_reconnect(
    viewer_id: &str,
    mut cfg: BotRunConfig,
    refresh: Option<IdentityRefresh>,
    mut cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
) -> Result<()> {
    let mut was_in_game = false;
    let mut attempt = 0u32;
    let mut refresh_failures = 0u32;
    loop {
        let mut joined_at: Option<Instant> = None;
        let res = run_bot_for(
            viewer_id,
            cfg.clone(),
            cancel.clone(),
            events.clone(),
            &mut joined_at,
        )
        .await;
        let Err(mut err) = res else { return Ok(()) };
        if let Some(at) = joined_at {
            was_in_game = true;
            if at.elapsed() >= HEALTHY {
                attempt = 0;
            }
        }
        if !was_in_game || !is_connection_lost(&err) {
            return Err(err);
        }

        // Wait, then get a valid login; a failed token refresh waits again.
        loop {
            attempt += 1;
            // Bots that dropped together should not all join in the same moment.
            let delay_secs = backoff_secs(attempt);
            let spread = if delay_secs == 0 {
                0
            } else {
                rand::random_range(0..3000)
            };
            let _ = events.send(BotEvent::Reconnecting {
                reason: format!("{err:#}"),
                attempt,
                delay_secs,
            });
            let next = async {
                tokio::time::sleep(Duration::from_secs(delay_secs) + Duration::from_millis(spread))
                    .await;
                match &refresh {
                    Some(refresh) => refresh().await.map(Some),
                    None => Ok(None),
                }
            };
            let next = tokio::select! {
                biased;
                _ = cancel.changed() => {
                    let _ = events.send(BotEvent::Disconnected("Stopped by user".into()));
                    return Ok(());
                }
                next = next => next,
            };
            match next {
                Ok(identity) => {
                    if let Some(identity) = identity {
                        cfg.identity = identity;
                    }
                    refresh_failures = 0;
                    break;
                }
                Err(e) => {
                    refresh_failures += 1;
                    err = e.context("token refresh failed");
                    if refresh_failures >= MAX_REFRESH_FAILURES {
                        return Err(err);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{BotRunState, ManhattanManager};
    use crate::wire::{Wire, num};
    use crate::worker::EngineMode;
    use anyhow::{Context, anyhow};
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::net::TcpListener;

    fn io(kind: ErrorKind) -> anyhow::Error {
        std::io::Error::from(kind).into()
    }

    #[test]
    fn only_lost_connections_are_retried() {
        for err in [
            std::io::Error::from_raw_os_error(if cfg!(windows) { 10054 } else { 104 }).into(),
            io(ErrorKind::ConnectionReset).context("play receive"),
            io(ErrorKind::ConnectionRefused).context("connect to host:1"),
            io(ErrorKind::UnexpectedEof),
            anyhow!("server closed connection"),
            anyhow!("play disconnect: translate multiplayer.disconnect.server_shutdown"),
            anyhow!("login rejected: Connection throttled! Please wait before reconnecting."),
            anyhow!("Mojang sessionserver rejected join (503 Service Unavailable): "),
            anyhow!("login rejected: \"All 16 bot slots are taken\""),
        ] {
            assert!(is_connection_lost(&err), "{err:#}");
        }
        for err in [
            anyhow!("play disconnect: translate multiplayer.disconnect.duplicate_login"),
            anyhow!("play disconnect: You are banned"),
            anyhow!("login rejected: multiplayer.disconnect.not_whitelisted"),
            anyhow!("Mojang sessionserver rejected join (403 Forbidden): "),
            anyhow!("incompatible Fleet welcome"),
            anyhow!("login rejected: \"Bot login refused: the secret has changed\""),
            anyhow!("play disconnect: Bot login refused: restart with a new pairing file"),
        ] {
            assert!(!is_connection_lost(&err), "{err:#}");
        }
    }

    /// Lets one bot into the game and returns its open connection.
    async fn let_in(listener: &TcpListener) -> Result<Wire> {
        let (socket, _) = listener.accept().await?;
        let mut io = Wire::new(socket);
        io.recv().await.context("handshake")?;
        io.recv().await.context("hello")?;
        io.send(2, &[]).await?; // login finished
        io.recv().await?; // acknowledged
        io.recv().await?; // client information
        io.send(3, &[]).await?; // configuration finished
        let pkt = io.recv().await?;
        assert_eq!(num(&mut pkt.as_slice())?, 3);
        Ok(io)
    }

    async fn wait_for(mgr: &ManhattanManager, state: BotRunState) {
        for _ in 0..500 {
            if mgr.snapshot("a").unwrap().state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never {state:?}: {:?}", mgr.snapshot("a").unwrap());
    }

    fn start(mgr: &ManhattanManager, port: u16, refresh: Option<IdentityRefresh>) {
        let cfg = BotRunConfig {
            host: "127.0.0.1".into(),
            port,
            identity: BotIdentity::Offline {
                username: "Bot".into(),
            },
            mode: EngineMode::JoinOnly,
            tags: vec![],
        };
        mgr.start_bot_with_refresh("a", cfg, refresh, &tokio::runtime::Handle::current())
            .unwrap();
    }

    #[tokio::test]
    async fn a_dropped_bot_joins_again_with_a_fresh_login_until_it_is_stopped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mgr = ManhattanManager::new();
        let refreshes = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&refreshes);
        let refresh: IdentityRefresh = Arc::new(move || {
            // The first refresh fails, like a login service that is down for a moment.
            let n = count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                anyhow::ensure!(n > 0, "login service down");
                Ok(BotIdentity::Offline {
                    username: "Bot".into(),
                })
            })
        });
        start(&mgr, listener.local_addr().unwrap().port(), Some(refresh));

        for _ in 0..3 {
            let io = let_in(&listener).await.unwrap();
            io.socket.set_zero_linger().unwrap(); // a reset, not an orderly close
            drop(io);
        }
        let _open = let_in(&listener).await.unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 4);
        assert!(mgr.is_running("a"));

        assert!(mgr.stop_bot("a"));
        wait_for(&mgr, BotRunState::Stopped).await;
        let again = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(again.is_err(), "a stopped bot joined again");
    }

    #[tokio::test]
    async fn a_fleet_bot_does_not_join_a_server_that_skips_its_check() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mgr = ManhattanManager::new();
        let cfg = BotRunConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            identity: BotIdentity::Fleet {
                username: "+bot001".into(),
                secret: crate::crypto::FleetSecret([7; 32]),
            },
            mode: EngineMode::JoinOnly,
            tags: vec![],
        };
        for challenge in [false, true] {
            mgr.start_bot("a", cfg.clone(), &tokio::runtime::Handle::current())
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut io = Wire::new(socket);
            io.recv().await.unwrap(); // handshake
            io.recv().await.unwrap(); // hello
            if challenge {
                // Asking for the proof on an unencrypted connection must not get one.
                let body = [
                    vec![0],
                    crate::wire::string("manhattan:bot_login"),
                    vec![1; 33],
                ];
                io.send(4, &body.concat()).await.unwrap();
            } else {
                io.send(2, &[]).await.unwrap(); // login finished
            }
            assert!(io.recv().await.is_err(), "the bot answered");
            wait_for(&mgr, BotRunState::Error).await;
        }
    }

    #[tokio::test]
    async fn a_first_connection_that_fails_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mgr = ManhattanManager::new();
        start(&mgr, port, None);
        wait_for(&mgr, BotRunState::Error).await;
    }
}
