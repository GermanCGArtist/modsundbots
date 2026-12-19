//! Autonomous Fleet v5 CLEAR_AREA worker & Minecraft 26.3 (protocol 777) client.

use crate::crypto::{
    format_uuid_no_dashes, join_mojang_session, minecraft_server_hash, offline_uuid,
    random_shared_secret, rsa_pkcs1_v15_encrypt,
};
use crate::entities::{EntityTracker, TrackedEntity};
use crate::fleet::{
    CHANNEL, MSG_WELCOME, PACKET_CHUNK, PacketReassembler, WelcomeBody, WorkGrant,
    chunk_report_msg, claim_work_msg, frame_for_wire, heartbeat_msg, hello_msg, phase_ack_msg,
};
use crate::movement::{self, Stepper, is_standable, look_at};
use crate::project::{Project, resolve_section_work};
use crate::protection::Protection;
use crate::protocol::{
    CB_ADD_ENTITY, CB_BLOCK_UPDATE, CB_CHUNK_BATCH_FINISHED, CB_CUSTOM_PAYLOAD, CB_DISCONNECT,
    CB_ENTITY_POSITION_SYNC, CB_FORGET_LEVEL_CHUNK, CB_KEEP_ALIVE, CB_LEVEL_CHUNK_WITH_LIGHT,
    CB_LOGIN, CB_MOVE_ENTITY_POS, CB_MOVE_ENTITY_POS_ROT, CB_PING, CB_PLAYER_POSITION,
    CB_REMOVE_ENTITIES, CB_RESPAWN, CB_SECTION_BLOCKS_UPDATE, CB_SET_ENTITY_DATA, CB_SET_HEALTH,
    CB_SET_HELD_SLOT, CB_TAKE_ITEM_ENTITY, CB_TELEPORT_ENTITY, Direction, PROTOCOL,
    PlayerActionKind, Pose, SB_ACCEPT_TELEPORTATION, SB_ATTACK, SB_CHUNK_BATCH_RECEIVED,
    SB_CLIENT_COMMAND, SB_CLIENT_TICK_END, SB_CUSTOM_PAYLOAD, SB_KEEP_ALIVE,
    SB_MOVE_PLAYER_POS_ROT, SB_PLAYER_ACTION, SB_PLAYER_LOADED, SB_PONG, SB_PUNCH,
    SB_SET_CARRIED_ITEM, encode_attack, encode_move_pos_rot, encode_player_action,
    encode_set_carried_item,
};
use crate::wire::{
    Wire, byte_array, encode_packet, num, read_bool, read_byte_array, read_f32, read_packet,
    string, text, var,
};
use crate::work::{Action, Assignment, Box3, Lock, World as WorkWorld};
use crate::world::World;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineMode {
    #[default]
    Worker,
    JoinOnly,
}

impl std::fmt::Display for EngineMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Worker => write!(f, "Fleet Worker"),
            Self::JoinOnly => write!(f, "Connect Only"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum BotIdentity {
    Offline {
        username: String,
    },
    Online {
        username: String,
        uuid: [u8; 16],
        access_token: String,
    },
}

impl BotIdentity {
    pub fn username(&self) -> &str {
        match self {
            Self::Offline { username } | Self::Online { username, .. } => username,
        }
    }

    pub fn uuid_bytes(&self) -> [u8; 16] {
        match self {
            Self::Offline { username } => offline_uuid(username),
            Self::Online { uuid, .. } => *uuid,
        }
    }

    pub fn is_online(&self) -> bool {
        matches!(self, Self::Online { .. })
    }
}

#[derive(Debug, Clone)]
pub struct BotRunConfig {
    pub host: String,
    pub port: u16,
    pub identity: BotIdentity,
    pub mode: EngineMode,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum BotEvent {
    Connecting,
    Authenticating,
    Connected,
    FleetWelcome {
        world_id: String,
        active_jobs: usize,
    },
    Position {
        x: f64,
        y: f64,
        z: f64,
    },
    Health {
        health: f32,
        food: i32,
    },
    LeaseClaimed {
        job_id: String,
        chunk_key: String,
    },
    ChunkDone {
        chunk_key: String,
        completed: u32,
    },
    Idle,
    Log(String),
    Disconnected(String),
}

pub fn disconnect_reason(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(512)])
        .split(char::is_control)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Resolve `_minecraft._tcp.<host>` SRV record when connecting to default port 25565 on a domain.
async fn resolve_minecraft_srv(host: &str, port: u16) -> (String, u16) {
    if port != 25565
        || host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        return (host.to_owned(), port);
    }
    let query = format!("_minecraft._tcp.{host}");
    #[cfg(windows)]
    let out = {
        let mut cmd = tokio::process::Command::new("nslookup");
        cmd.args(["-type=srv", &query]);
        cmd.creation_flags(0x0800_0000);
        cmd.output().await.ok()
    };
    #[cfg(not(windows))]
    let out = tokio::process::Command::new("dig")
        .args(["+short", "SRV", &query])
        .output()
        .await
        .ok();
    let Some(out) = out.filter(|o| o.status.success()) else {
        return (host.to_owned(), port);
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    #[cfg(windows)]
    {
        let mut srv_port: Option<u16> = None;
        let mut srv_host: Option<String> = None;
        for line in stdout.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("port")
                && let Some((_, val)) = rest.split_once('=')
                && let Ok(p) = val.trim().parse::<u16>()
            {
                srv_port = Some(p);
            } else if let Some(rest) = l.strip_prefix("svr hostname")
                && let Some((_, val)) = rest.split_once('=')
            {
                let h = val.trim().trim_end_matches('.');
                if !h.is_empty() {
                    srv_host = Some(h.to_owned());
                }
            }
        }
        if let (Some(h), Some(p)) = (srv_host, srv_port) {
            return (h, p);
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(line) = stdout.lines().next() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4
                && let Ok(p) = parts[2].parse::<u16>()
            {
                let h = parts[3].trim_end_matches('.');
                if !h.is_empty() {
                    return (h.to_owned(), p);
                }
            }
        }
    }
    (host.to_owned(), port)
}

async fn connect_play(
    cfg: &BotRunConfig,
    events: &mpsc::UnboundedSender<BotEvent>,
) -> Result<Wire> {
    let username = cfg.identity.username();
    let uuid_bytes = cfg.identity.uuid_bytes();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let (target_host, target_port) = resolve_minecraft_srv(&cfg.host, cfg.port).await;
    if target_host != cfg.host || target_port != cfg.port {
        let _ = events.send(BotEvent::Log(format!(
            "Resolved SRV {} -> {target_host}:{target_port}",
            cfg.host
        )));
    }

    let mut attempts = 0;
    let (mut io, first) = loop {
        attempts += 1;
        let stream = TcpStream::connect((target_host.as_str(), target_port))
            .await
            .with_context(|| format!("connect to {target_host}:{target_port}"))?;
        stream.set_nodelay(true)?;
        let mut io = Wire::new(stream);
        io.send(
            0,
            &[
                var(PROTOCOL),
                string(&target_host),
                target_port.to_be_bytes().to_vec(),
                vec![2],
            ]
            .concat(),
        )
        .await?;

        let first = async {
            io.send(0, &[string(username), uuid_bytes.to_vec()].concat())
                .await?;
            io.recv().await
        }
        .await;
        match first {
            Ok(packet) => break (io, packet),
            Err(err)
                if attempts < 3
                    && err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::BrokenPipe
                        )
                    }) =>
            {
                let _ = events.send(BotEvent::Log(format!(
                    "connection reset before login response, retry {attempts}"
                )));
                tokio::time::sleep(Duration::from_millis(500 * attempts)).await;
            }
            Err(err) => return Err(err.context("no login response")),
        }
    };

    let mut first = Some(first);
    loop {
        let packet = match first.take() {
            Some(packet) => packet,
            None => io.recv().await.context("login receive")?,
        };
        let mut b = packet.as_slice();
        let id = num(&mut b)?;
        match id {
            0 => bail!("login rejected: {}", text(&mut b)?),
            1 => {
                let server_id = text(&mut b)?;
                let public_key = read_byte_array(&mut b)?;
                let challenge = read_byte_array(&mut b)?;
                let should_auth = read_bool(&mut b)?;
                let shared_secret = random_shared_secret();

                if should_auth {
                    let BotIdentity::Online {
                        uuid, access_token, ..
                    } = &cfg.identity
                    else {
                        bail!(
                            "Server requires online Microsoft authentication; select an MSA account"
                        );
                    };
                    let _ = events.send(BotEvent::Authenticating);
                    let server_hash = minecraft_server_hash(server_id, &shared_secret, public_key);
                    let profile_hex = format_uuid_no_dashes(uuid);
                    join_mojang_session(&http, access_token, &profile_hex, &server_hash).await?;
                }

                let enc_secret = rsa_pkcs1_v15_encrypt(public_key, &shared_secret)?;
                let enc_challenge = rsa_pkcs1_v15_encrypt(public_key, challenge)?;
                io.send(
                    1,
                    &[byte_array(&enc_secret), byte_array(&enc_challenge)].concat(),
                )
                .await?;
                io.enable_encryption(shared_secret);
            }
            2 => {
                io.send(3, &[]).await?;
                break;
            }
            3 => io.compression = Some(num(&mut b)?),
            4 => io.send(2, &[var(num(&mut b)?), vec![0]].concat()).await?,
            5 => io.send(4, &[b, &[0]].concat()).await?,
            id => bail!("unexpected login packet {id}"),
        }
    }

    loop {
        let packet = io.recv().await.context("configuration receive")?;
        let mut b = packet.as_slice();
        match num(&mut b)? {
            0 => io.send(1, &[b, &[0]].concat()).await?,
            2 => bail!("configuration rejected: {}", disconnect_reason(b)),
            3 => {
                io.send(3, &[]).await?;
                break;
            }
            4 => io.send(4, b).await?,
            5 => io.send(5, b).await?,
            15 => io.send(7, &[0]).await?,
            20 => bail!("server requires code of conduct acceptance"),
            _ => {}
        }
    }
    Ok(io)
}

struct ActiveLease {
    job_id: String,
    project_hash: String,
    chunk_key: String,
    lease_epoch: i64,
    assignment: Assignment,
    boxes: Vec<Box3>,
    skipped: HashSet<(i32, i32, i32)>,
}

struct PendingReport {
    msg_id: String,
    job_id: String,
    chunk_key: String,
    outcome: String,
    reason: String,
    lease_epoch: i64,
    claim_id: Option<String>,
    known_project_hash: Option<String>,
    last_sent: Instant,
}

struct PendingBreak {
    pos: (i32, i32, i32),
    started_tick: u64,
    stop_sent: bool,
    retries: u8,
}

#[path = "spectator.rs"]
mod spectator;
struct WorkerState {
    viewer: spectator::Spectator,
    name: String,
    server_label: String,
    mode: EngineMode,
    tags: Vec<String>,
    pose: Pose,
    world: World,
    stepper: Stepper,
    reassembler: PacketReassembler,
    locks: Protection,
    lock_boxes: Vec<Lock>,
    work_world: WorkWorld,
    health: f32,
    food: i32,
    air_supply: i32,
    living_flags: u8,
    self_entity_id: i32,
    entities: EntityTracker,
    last_attack_tick: u64,
    kiting_until_tick: u64,
    last_defend_log_tick: u64,
    last_defend_mob_id: Option<i32>,
    held_slot: i16,
    block_seq: i32,
    tick_num: u64,
    joined: bool,
    positioned: bool,
    chunk_seen: bool,
    loaded: bool,
    welcome: bool,
    loaded_at: Option<Instant>,
    project_cache: HashMap<String, Project>,
    last_project_hash: Option<String>,
    active_lease: Option<ActiveLease>,
    pending_claim: Option<String>,
    pending_report: Option<PendingReport>,
    pending_break: Option<PendingBreak>,
    path_target: Option<(i32, i32, i32)>,
    claim_serial: u32,
    completed_chunks: u32,
    next_claim: Instant,
    next_heartbeat: Instant,
    events: mpsc::UnboundedSender<BotEvent>,
}

impl WorkerState {
    fn new(viewer_id: &str, cfg: &BotRunConfig, events: mpsc::UnboundedSender<BotEvent>) -> Self {
        let now = Instant::now();
        let server_label = format!("{}:{}", cfg.host, cfg.port);
        Self {
            viewer: spectator::Spectator::new(viewer_id),
            name: cfg.identity.username().to_owned(),
            server_label: server_label.clone(),
            mode: cfg.mode,
            tags: cfg.tags.clone(),
            pose: Pose::default(),
            world: World::default(),
            stepper: Stepper::default(),
            reassembler: PacketReassembler::default(),
            locks: Protection::empty(),
            lock_boxes: Vec::new(),
            work_world: WorkWorld::new(server_label, "minecraft:overworld")
                .unwrap_or_else(|_| WorkWorld::new("remote", "minecraft:overworld").unwrap()),
            health: 20.0,
            food: 20,
            air_supply: 300,
            living_flags: 0,
            self_entity_id: -1,
            entities: EntityTracker::default(),
            last_attack_tick: 0,
            kiting_until_tick: 0,
            last_defend_log_tick: 0,
            last_defend_mob_id: None,
            held_slot: 0,
            block_seq: 0,
            tick_num: 0,
            joined: false,
            positioned: false,
            chunk_seen: false,
            loaded: false,
            welcome: false,
            loaded_at: None,
            project_cache: HashMap::new(),
            last_project_hash: None,
            active_lease: None,
            pending_claim: None,
            pending_report: None,
            pending_break: None,
            path_target: None,
            claim_serial: 0,
            completed_chunks: 0,
            next_claim: now,
            next_heartbeat: now + Duration::from_secs(2),
            events,
        }
    }

    fn emit(&self, ev: BotEvent) {
        let _ = self.events.send(ev);
    }

    fn apply_locks(&mut self, locks: Protection) {
        self.lock_boxes = locks.to_locks(&self.work_world.server);
        self.locks = locks;
        if let (Some(pb), Some(lease)) = (&self.pending_break, &self.active_lease)
            && !lease.assignment.permits(
                &self.work_world,
                &lease.chunk_key,
                lease.lease_epoch,
                now_ms(),
                Action::Break,
                pb.pos.0,
                pb.pos.1,
                pb.pos.2,
                &self.lock_boxes,
            )
        {
            self.pending_break = None;
            self.stepper.clear_path();
        }
    }

    async fn handle_fleet_envelope(&mut self, tx_wire: &mut WireWriter, msg: Value) -> Result<()> {
        ensure!(msg["v"] == 5, "unexpected Fleet protocol");
        let msg_type = msg["type"].as_str().unwrap_or("");
        let body = &msg["body"];
        match msg_type {
            PACKET_CHUNK => {
                if let Some(full) = self.reassembler.accept_value("server", body)? {
                    let inner: Value = serde_json::from_str(&full)?;
                    return Box::pin(self.handle_fleet_envelope(tx_wire, inner)).await;
                }
            }
            MSG_WELCOME => {
                let welcome: WelcomeBody = serde_json::from_value(body.clone())?;
                ensure!(welcome.is_compatible(), "incompatible Fleet welcome");
                let world_id = if welcome.world_id.trim().is_empty() {
                    self.server_label.clone()
                } else {
                    welcome.world_id.clone()
                };
                self.work_world = WorkWorld::new(world_id.clone(), "minecraft:overworld")?;
                self.apply_locks(welcome.locks);
                let active_jobs = welcome.snapshot["jobs"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter(|j| j["status"].as_str() == Some("ACTIVE"))
                            .count()
                    })
                    .unwrap_or(0);
                if welcome.pending {
                    tx_wire
                        .send_fleet(&phase_ack_msg(self.locks.revision))
                        .await?;
                }
                self.welcome = true;
                self.emit(BotEvent::FleetWelcome {
                    world_id,
                    active_jobs,
                });
            }
            "phase_sync" => {
                let locks: Protection = serde_json::from_value(body["locks"].clone())?;
                self.apply_locks(locks);
                tx_wire
                    .send_fleet(&phase_ack_msg(self.locks.revision))
                    .await?;
            }
            "work_lease" => {
                let grant: WorkGrant = serde_json::from_value(body.clone())?;
                if let Some(cid) = &grant.claim_id {
                    if self.pending_claim.as_deref() == Some(cid.as_str()) {
                        self.pending_claim = None;
                    }
                } else {
                    self.pending_claim = None;
                }
                if grant.idle {
                    if self.active_lease.is_none() {
                        self.emit(BotEvent::Idle);
                    }
                    return Ok(());
                }

                let job_id = grant.job_id.context("work_lease missing jobId")?;
                let chunk_key = grant.chunk_key.context("work_lease missing chunkKey")?;
                let project_hash = grant.project_hash.unwrap_or_default();
                if let Some(pjson) = grant.project_json {
                    let proj: Project = serde_json::from_str(&pjson)
                        .context("failed to parse projectJson from work_lease")?;
                    if !project_hash.is_empty() {
                        self.project_cache.insert(project_hash.clone(), proj);
                    }
                }
                if !project_hash.is_empty() {
                    self.last_project_hash = Some(project_hash.clone());
                }
                let proj = self
                    .project_cache
                    .get(&project_hash)
                    .with_context(|| format!("missing cached project for hash {project_hash}"))?;
                let work = resolve_section_work(proj, &chunk_key)?;
                if !work.kind.eq_ignore_ascii_case("CLEAR_AREA") {
                    let msg_id = uuid::Uuid::new_v4().to_string();
                    let reason =
                        format!("Rust worker only supports CLEAR_AREA (got {})", work.kind);
                    let rep = chunk_report_msg(
                        &msg_id,
                        &job_id,
                        &chunk_key,
                        "DEFERRED",
                        &reason,
                        grant.lease_epoch,
                        false,
                        None,
                        Some(&project_hash),
                    );
                    tx_wire.send_fleet(&rep).await?;
                    self.emit(BotEvent::Log(reason));
                    return Ok(());
                }
                let assignment = Assignment {
                    world: self.work_world.clone(),
                    id: chunk_key.clone(),
                    revision: grant.lease_epoch,
                    expires_ms: grant.lease_expires_at_ms,
                    actions: [Action::Break].into_iter().collect(),
                    allowed: work.boxes.clone(),
                    excluded: Vec::new(),
                };
                self.emit(BotEvent::LeaseClaimed {
                    job_id: job_id.clone(),
                    chunk_key: chunk_key.clone(),
                });
                self.active_lease = Some(ActiveLease {
                    job_id,
                    project_hash,
                    chunk_key,
                    lease_epoch: grant.lease_epoch,
                    assignment,
                    boxes: work.boxes,
                    skipped: HashSet::new(),
                });
                self.pending_break = None;
                self.path_target = None;
                self.stepper.clear_path();
            }
            "lease_renewal" => {
                let job = body["job"].as_str().unwrap_or("");
                let key = body["key"].as_str().unwrap_or("");
                let epoch = body["epoch"].as_i64().unwrap_or(0);
                let expires = body["expires"].as_i64().unwrap_or(0);
                if let Some(lease) = &mut self.active_lease
                    && lease.job_id == job
                    && lease.chunk_key == key
                    && lease.lease_epoch == epoch
                {
                    lease.assignment.expires_ms = expires;
                }
            }
            "report_ack" => {
                let msg_id = body["msgId"].as_str().unwrap_or("");
                if self
                    .pending_report
                    .as_ref()
                    .is_some_and(|r| r.msg_id == msg_id)
                {
                    let accepted = body["accepted"].as_bool().unwrap_or(false);
                    let chunk_key = body["chunkKey"].as_str().unwrap_or("").to_owned();
                    if accepted {
                        self.completed_chunks += 1;
                    }
                    self.emit(BotEvent::ChunkDone {
                        chunk_key,
                        completed: self.completed_chunks,
                    });
                    self.pending_report = None;
                }
            }
            "worker_command" => {
                if body["action"].as_str() == Some("stop") {
                    self.active_lease = None;
                    self.pending_break = None;
                    self.path_target = None;
                    self.stepper.clear_path();
                    self.emit(BotEvent::Log("Received Fleet stop command".into()));
                }
            }
            "error" => {
                bail!("Fleet error: {body}");
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_server_packet(
        &mut self,
        tx_wire: &mut WireWriter,
        packet: Vec<u8>,
    ) -> Result<()> {
        let mut b = packet.as_slice();
        match num(&mut b)? {
            CB_CHUNK_BATCH_FINISHED => {
                tx_wire
                    .send(SB_CHUNK_BATCH_RECEIVED, &8f32.to_be_bytes())
                    .await?;
            }
            CB_BLOCK_UPDATE => {
                let (pos, state) = self.world.apply_block_update(b)?;
                if state == 0 && self.pending_break.as_ref().is_some_and(|pb| pb.pos == pos) {
                    self.pending_break = None;
                }
            }
            CB_SECTION_BLOCKS_UPDATE => {
                self.world.apply_section_blocks_update(b)?;
                if self
                    .pending_break
                    .as_ref()
                    .is_some_and(|pb| self.world.is_air(pb.pos.0, pb.pos.1, pb.pos.2))
                {
                    self.pending_break = None;
                }
            }
            CB_FORGET_LEVEL_CHUNK => {
                self.world.apply_forget_chunk(b)?;
            }
            CB_CUSTOM_PAYLOAD if self.mode == EngineMode::Worker => {
                if text(&mut b)? == CHANNEL {
                    let msg: Value = serde_json::from_str(text(&mut b)?)?;
                    self.handle_fleet_envelope(tx_wire, msg).await?;
                }
            }
            CB_DISCONNECT => bail!("play disconnect: {}", disconnect_reason(b)),
            CB_KEEP_ALIVE => {
                ensure!(b.len() == 8, "invalid keepalive");
                tx_wire.send(SB_KEEP_ALIVE, b).await?;
            }
            CB_LEVEL_CHUNK_WITH_LIGHT => {
                ensure!(b.len() > 8, "truncated chunk");
                self.world.apply_chunk_packet(b)?;
                self.chunk_seen = true;
            }
            CB_ADD_ENTITY => {
                let _ = self.entities.apply_add_entity(b);
            }
            CB_REMOVE_ENTITIES => {
                let _ = self.entities.apply_remove_entities(b);
            }
            CB_TAKE_ITEM_ENTITY => {
                let _ = self.entities.apply_take_item_entity(b);
            }
            CB_MOVE_ENTITY_POS => {
                let _ = self.entities.apply_move_entity(b);
            }
            CB_MOVE_ENTITY_POS_ROT => {
                let _ = self.entities.apply_move_entity(b);
            }
            CB_ENTITY_POSITION_SYNC => {
                let _ = self.entities.apply_position_sync(b);
            }
            CB_TELEPORT_ENTITY => {
                let _ = self.entities.apply_teleport_entity(b);
            }
            CB_SET_ENTITY_DATA => {
                if self.self_entity_id >= 0 {
                    let _ = self.entities.apply_set_entity_data(
                        self.self_entity_id,
                        b,
                        &mut self.air_supply,
                        &mut self.living_flags,
                    );
                }
            }
            CB_LOGIN => {
                if b.len() >= 4 {
                    self.self_entity_id = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                }
                self.entities.clear();
                self.joined = true;
                if self.mode == EngineMode::Worker {
                    tx_wire
                        .send(
                            SB_CUSTOM_PAYLOAD,
                            &[string("minecraft:register"), CHANNEL.as_bytes().to_vec()].concat(),
                        )
                        .await?;
                    tx_wire.send_fleet(&hello_msg("WORKER", &self.tags)).await?;
                }
            }
            CB_PING => tx_wire.send(SB_PONG, b).await?,
            CB_PLAYER_POSITION => {
                tx_wire
                    .send(SB_ACCEPT_TELEPORTATION, &self.pose.teleport(b)?)
                    .await?;
                self.positioned = true;
                self.stepper.reset();
                self.pending_break = None;
                self.path_target = None;
                self.emit(BotEvent::Position {
                    x: self.pose.xyz[0],
                    y: self.pose.xyz[1],
                    z: self.pose.xyz[2],
                });
            }
            CB_RESPAWN => {
                self.entities.clear();
                self.stepper.reset();
                self.pending_break = None;
                self.path_target = None;
            }
            CB_SET_HEALTH => {
                self.health = read_f32(&mut b)?;
                self.food = num(&mut b)? as i32;
                self.emit(BotEvent::Health {
                    health: self.health,
                    food: self.food,
                });
                if self.health <= 0.0 {
                    tx_wire.send(SB_CLIENT_COMMAND, &var(0)).await?;
                    self.emit(BotEvent::Log("Respawning after death".into()));
                }
            }
            CB_SET_HELD_SLOT => {
                self.held_slot = num(&mut b)? as i16;
            }
            _ => {}
        }

        if self.positioned && self.chunk_seen && self.joined && !self.loaded {
            tx_wire.send(SB_PLAYER_LOADED, &[]).await?;
            self.loaded = true;
            self.loaded_at = Some(Instant::now());
            self.emit(BotEvent::Connected);
        }
        Ok(())
    }

    fn set_defend_goal(&mut self, goal: (i32, i32, i32)) {
        let start = self.pose.block_pos();
        if let Some(path) = movement::find_path(
            &self.world,
            start,
            |x, y, z| x == goal.0 && (y - goal.1).abs() <= 1 && z == goal.2,
            |x, y, z| (x - goal.0).abs() + (y - goal.1).abs() + (z - goal.2).abs(),
            128,
        ) {
            self.stepper.set_path(path);
        }
    }

    async fn step_defend_mob(
        &mut self,
        tx_wire: &mut WireWriter,
        mob: TrackedEntity,
    ) -> Result<()> {
        if let Some(pb) = self.pending_break.take() {
            self.block_seq += 1;
            let _ = tx_wire
                .send(
                    SB_PLAYER_ACTION,
                    &encode_player_action(
                        PlayerActionKind::AbortDestroyBlock,
                        pb.pos.0,
                        pb.pos.1,
                        pb.pos.2,
                        Direction::Up,
                        self.block_seq,
                    ),
                )
                .await;
        }
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let tx = mob.xyz[0];
        let ty = mob.xyz[1] + 0.9;
        let tz = mob.xyz[2];
        let dx = tx - ex;
        let dy = ty - ey;
        let dz = tz - ez;
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        let (yaw, pitch) = look_at(ex, ey, ez, tx, ty, tz);
        self.pose.angles = [yaw, pitch];

        if mob.name == "creeper" && self.tick_num < self.kiting_until_tick {
            let away = (
                self.pose.xyz[0].floor() as i32 - dx.signum() as i32 * 4,
                self.pose.xyz[1].floor() as i32,
                self.pose.xyz[2].floor() as i32 - dz.signum() as i32 * 4,
            );
            self.set_defend_goal(away);
            return Ok(());
        }

        if dist <= 3.25 {
            if self.tick_num >= self.last_attack_tick + 13 {
                tx_wire.send(SB_ATTACK, &encode_attack(mob.id)).await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.last_attack_tick = self.tick_num;
                if mob.name == "creeper" {
                    self.kiting_until_tick = self.tick_num + 10;
                }
                if self.last_defend_mob_id != Some(mob.id)
                    || self.tick_num >= self.last_defend_log_tick + 40
                {
                    self.emit(BotEvent::Log(format!(
                        "Defending against {} ({dist:.1}m)",
                        mob.name
                    )));
                    self.last_defend_mob_id = Some(mob.id);
                    self.last_defend_log_tick = self.tick_num;
                }
            }
            if mob.name != "creeper" && dist > 2.2 {
                let goal = (
                    tx.floor() as i32,
                    mob.xyz[1].floor() as i32,
                    tz.floor() as i32,
                );
                self.set_defend_goal(goal);
            } else {
                self.stepper.clear_path();
            }
        } else {
            let goal = (
                tx.floor() as i32,
                mob.xyz[1].floor() as i32,
                tz.floor() as i32,
            );
            self.set_defend_goal(goal);
        }
        Ok(())
    }

    async fn on_tick(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        self.view_tick();
        if !self.loaded {
            return Ok(());
        }
        self.tick_num += 1;
        let now = Instant::now();

        if self.mode == EngineMode::JoinOnly {
            let (on_ground, h_coll) = self.stepper.tick(&mut self.pose, &self.world);
            tx_wire
                .send(
                    SB_MOVE_PLAYER_POS_ROT,
                    &encode_move_pos_rot(&self.pose, on_ground, h_coll),
                )
                .await?;
            tx_wire.send(SB_CLIENT_TICK_END, &[]).await?;
            return Ok(());
        }

        if !self.welcome {
            return Ok(());
        }

        if self
            .loaded_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(1500))
        {
            return Ok(());
        }

        if now >= self.next_heartbeat {
            let (job_id, chunk_key, epoch, phase, step) = match &self.active_lease {
                Some(l) => (
                    Some(l.job_id.as_str()),
                    Some(l.chunk_key.as_str()),
                    l.lease_epoch,
                    "WORKING",
                    "clear_area",
                ),
                None => (None, None, 0, "IDLE", ""),
            };
            tx_wire
                .send_fleet(&heartbeat_msg(
                    self.health,
                    self.food,
                    34,
                    false,
                    job_id,
                    chunk_key,
                    phase,
                    epoch,
                    step,
                ))
                .await?;
            self.next_heartbeat = now + Duration::from_secs(5);
        }

        if let Some(rep) = &mut self.pending_report
            && now.duration_since(rep.last_sent) >= Duration::from_secs(3)
        {
            let msg = chunk_report_msg(
                &rep.msg_id,
                &rep.job_id,
                &rep.chunk_key,
                &rep.outcome,
                &rep.reason,
                rep.lease_epoch,
                true,
                rep.claim_id.as_deref(),
                rep.known_project_hash.as_deref(),
            );
            tx_wire.send_fleet(&msg).await?;
            rep.last_sent = now;
        }

        if self.active_lease.is_none()
            && self.pending_report.is_none()
            && self.pending_claim.is_none()
            && now >= self.next_claim
        {
            self.claim_serial += 1;
            let cid = format!("{}-{}", self.name, self.claim_serial);
            let msg = claim_work_msg(&cid, self.last_project_hash.as_deref());
            tx_wire.send_fleet(&msg).await?;
            self.pending_claim = Some(cid);
            self.next_claim = now + Duration::from_secs(2);
        }

        if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, 5.5) {
            self.step_defend_mob(tx_wire, mob).await?;
            let (on_ground, h_coll) = self.stepper.tick(&mut self.pose, &self.world);
            tx_wire
                .send(
                    SB_MOVE_PLAYER_POS_ROT,
                    &encode_move_pos_rot(&self.pose, on_ground, h_coll),
                )
                .await?;
            tx_wire.send(SB_CLIENT_TICK_END, &[]).await?;
            return Ok(());
        }

        if self.active_lease.is_some() {
            self.step_active_lease(tx_wire).await?;
        }

        let (on_ground, h_coll) = self.stepper.tick(&mut self.pose, &self.world);
        if self.tick_num.is_multiple_of(5) {
            self.emit(BotEvent::Position {
                x: self.pose.xyz[0],
                y: self.pose.xyz[1],
                z: self.pose.xyz[2],
            });
        }
        tx_wire
            .send(
                SB_MOVE_PLAYER_POS_ROT,
                &encode_move_pos_rot(&self.pose, on_ground, h_coll),
            )
            .await?;
        tx_wire.send(SB_CLIENT_TICK_END, &[]).await?;
        Ok(())
    }

    async fn step_active_lease(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let now_millis = now_ms();
        let (loaded, center, next_target) = {
            let lease = self.active_lease.as_ref().unwrap();
            if now_millis >= lease.assignment.expires_ms {
                self.pending_break = None;
                self.stepper.clear_path();
                return Ok(());
            }
            let loaded = lease.boxes.iter().all(|b| self.world.is_box_loaded(b));
            let b0 = lease.boxes[0];
            let center = (
                (b0.x + b0.east).div_euclid(2),
                b0.top + 1,
                (b0.z + b0.south).div_euclid(2),
            );
            let target = if loaded {
                pick_next_target(
                    &self.world,
                    &lease.boxes,
                    &lease.assignment,
                    &self.work_world,
                    &lease.chunk_key,
                    lease.lease_epoch,
                    now_millis,
                    &self.lock_boxes,
                    &lease.skipped,
                    &self.pose,
                )
            } else {
                None
            };
            (loaded, center, target)
        };

        if !loaded {
            self.walk_toward(center);
            return Ok(());
        }

        let Some(target) = next_target else {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            let lease = self.active_lease.take().unwrap();
            let (outcome, reason) = if lease.skipped.is_empty() {
                ("DONE".to_owned(), "cleared".to_owned())
            } else {
                (
                    "DEFERRED".to_owned(),
                    format!("{} unbreakable block(s)", lease.skipped.len()),
                )
            };
            let msg_id = uuid::Uuid::new_v4().to_string();
            self.claim_serial += 1;
            let next_cid = format!("{}-{}", self.name, self.claim_serial);
            let msg = chunk_report_msg(
                &msg_id,
                &lease.job_id,
                &lease.chunk_key,
                &outcome,
                &reason,
                lease.lease_epoch,
                true,
                Some(&next_cid),
                Some(&lease.project_hash),
            );
            tx_wire.send_fleet(&msg).await?;
            self.pending_claim = Some(next_cid.clone());
            self.pending_report = Some(PendingReport {
                msg_id,
                job_id: lease.job_id,
                chunk_key: lease.chunk_key,
                outcome,
                reason,
                lease_epoch: lease.lease_epoch,
                claim_id: Some(next_cid),
                known_project_hash: Some(lease.project_hash),
                last_sent: Instant::now(),
            });
            self.path_target = None;
            self.stepper.clear_path();
            return Ok(());
        };

        let (bx, by, bz) = target;
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let tx = f64::from(bx) + 0.5;
        let ty = f64::from(by) + 0.5;
        let tz = f64::from(bz) + 0.5;
        let dist = ((ex - tx).powi(2) + (ey - ty).powi(2) + (ez - tz).powi(2)).sqrt();

        if dist <= 4.0 {
            self.stepper.clear_path();
            self.path_target = None;
            let (yaw, pitch) = look_at(ex, ey, ez, tx, ty, tz);
            self.pose.angles = [yaw, pitch];
            let face = best_face(ex, ey, ez, tx, ty, tz);

            if self
                .pending_break
                .as_ref()
                .is_some_and(|pb| pb.pos != target)
            {
                let old = self.pending_break.take().unwrap();
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }

            if let Some(pb) = &mut self.pending_break {
                let elapsed = self.tick_num - pb.started_tick;
                if elapsed >= 12 && !pb.stop_sent {
                    self.block_seq += 1;
                    tx_wire
                        .send(
                            SB_PLAYER_ACTION,
                            &encode_player_action(
                                PlayerActionKind::StopDestroyBlock,
                                bx,
                                by,
                                bz,
                                face,
                                self.block_seq,
                            ),
                        )
                        .await?;
                    tx_wire.send(SB_PUNCH, &[]).await?;
                    pb.stop_sent = true;
                } else if elapsed >= 22 {
                    let retries = pb.retries + 1;
                    self.block_seq += 1;
                    tx_wire
                        .send(
                            SB_PLAYER_ACTION,
                            &encode_player_action(
                                PlayerActionKind::AbortDestroyBlock,
                                bx,
                                by,
                                bz,
                                face,
                                self.block_seq,
                            ),
                        )
                        .await?;
                    self.pending_break = None;
                    if retries >= 4 {
                        if let Some(lease) = &mut self.active_lease {
                            lease.skipped.insert(target);
                        }
                    } else {
                        let next_slot = if self.held_slot == 0 { 1 } else { 0 };
                        self.held_slot = next_slot;
                        tx_wire
                            .send(SB_SET_CARRIED_ITEM, &encode_set_carried_item(next_slot))
                            .await?;
                        self.block_seq += 1;
                        tx_wire
                            .send(
                                SB_PLAYER_ACTION,
                                &encode_player_action(
                                    PlayerActionKind::StartDestroyBlock,
                                    bx,
                                    by,
                                    bz,
                                    face,
                                    self.block_seq,
                                ),
                            )
                            .await?;
                        tx_wire.send(SB_PUNCH, &[]).await?;
                        self.pending_break = Some(PendingBreak {
                            pos: target,
                            started_tick: self.tick_num,
                            stop_sent: false,
                            retries,
                        });
                    }
                }
            } else {
                if self.held_slot != 0 {
                    self.held_slot = 0;
                    tx_wire
                        .send(SB_SET_CARRIED_ITEM, &encode_set_carried_item(0))
                        .await?;
                }
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::StartDestroyBlock,
                            bx,
                            by,
                            bz,
                            face,
                            self.block_seq,
                        ),
                    )
                    .await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.pending_break = Some(PendingBreak {
                    pos: target,
                    started_tick: self.tick_num,
                    stop_sent: false,
                    retries: 0,
                });
            }
        } else {
            if let Some(old) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }
            self.walk_toward(target);
        }

        Ok(())
    }

    async fn maybe_abort_break(
        &mut self,
        tx_wire: &mut WireWriter,
        pos: (i32, i32, i32),
    ) -> Result<()> {
        if !self.world.is_air(pos.0, pos.1, pos.2) {
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_PLAYER_ACTION,
                    &encode_player_action(
                        PlayerActionKind::AbortDestroyBlock,
                        pos.0,
                        pos.1,
                        pos.2,
                        Direction::Up,
                        self.block_seq,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    fn walk_toward(&mut self, target: (i32, i32, i32)) {
        if self.stepper.has_path() && self.path_target == Some(target) {
            return;
        }
        self.path_target = Some(target);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let tx = f64::from(target.0) + 0.5;
        let ty = f64::from(target.1) + 0.5;
        let tz = f64::from(target.2) + 0.5;
        let path = movement::find_path(
            &self.world,
            start,
            |x, y, z| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7 && (x, z) != (target.0, target.2)
            },
            |x, y, z| ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs()) * 10,
            2500,
        );
        if let Some(p) = path
            && !p.is_empty()
        {
            self.stepper.set_path(p);
            return;
        }
        if let Some(p) = movement::find_path(
            &self.world,
            start,
            |x, y, z| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            },
            |x, y, z| ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs()) * 10,
            2500,
        ) {
            self.stepper.set_path(p);
        }
    }
}

fn nearest_standable(world: &World, pos: (i32, i32, i32)) -> (i32, i32, i32) {
    if is_standable(world, pos.0, pos.1, pos.2) {
        return pos;
    }
    let mut best = pos;
    let mut best_d2 = i32::MAX;
    for dy in -2..=2 {
        for dz in -1..=1 {
            for dx in -1..=1 {
                let c = (pos.0 + dx, pos.1 + dy, pos.2 + dz);
                if is_standable(world, c.0, c.1, c.2) {
                    let d2 = dx * dx + dy * dy + dz * dz;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best = c;
                    }
                }
            }
        }
    }
    best
}

fn best_face(ex: f64, ey: f64, ez: f64, tx: f64, ty: f64, tz: f64) -> Direction {
    let dx = ex - tx;
    let dy = ey - ty;
    let dz = ez - tz;
    if dy.abs() >= dx.abs() && dy.abs() >= dz.abs() {
        if dy >= 0.0 {
            Direction::Up
        } else {
            Direction::Down
        }
    } else if dx.abs() >= dz.abs() {
        if dx >= 0.0 {
            Direction::East
        } else {
            Direction::West
        }
    } else if dz >= 0.0 {
        Direction::South
    } else {
        Direction::North
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_next_target(
    world: &World,
    boxes: &[Box3],
    assignment: &Assignment,
    work_world: &WorkWorld,
    chunk_key: &str,
    lease_epoch: i64,
    now_millis: i64,
    locks: &[Lock],
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let pz = pose.xyz[2];
    let feet = pose.block_pos();
    let mut best_score = f64::MAX;
    let mut best_pos = None;

    for b in boxes {
        for z in b.z..=b.south {
            for x in b.x..=b.east {
                let mut col_top = None;
                for y in (b.y..=b.top).rev() {
                    if skipped.contains(&(x, y, z)) || world.is_air(x, y, z) {
                        continue;
                    }
                    if assignment.permits(
                        work_world,
                        chunk_key,
                        lease_epoch,
                        now_millis,
                        Action::Break,
                        x,
                        y,
                        z,
                        locks,
                    ) {
                        col_top = Some(y);
                        break;
                    }
                }
                let Some(y) = col_top else { continue };
                let d2 = (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                let feet_penalty = if x == feet.0 && z == feet.2 && y == feet.1 - 1 {
                    9.0
                } else {
                    0.0
                };
                let score = d2 + feet_penalty - f64::from(y - b.y) * 0.5;
                if score < best_score - 1e-6
                    || ((score - best_score).abs() <= 1e-6 && Some((x, y, z)) < best_pos)
                {
                    best_score = score;
                    best_pos = Some((x, y, z));
                }
            }
        }
    }
    best_pos
}

struct WireWriter {
    compression: Option<usize>,
    enc: Option<crate::crypto::Aes128Cfb8>,
    tx: tokio::net::tcp::OwnedWriteHalf,
}

impl WireWriter {
    async fn send(&mut self, id: usize, data: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let frame = encode_packet(id, data, self.compression, self.enc.as_mut())?;
        self.tx.write_all(&frame).await?;
        Ok(())
    }

    async fn send_fleet(&mut self, envelope: &Value) -> Result<()> {
        let raw = envelope.to_string();
        for frame in frame_for_wire(&raw)? {
            self.send(
                SB_CUSTOM_PAYLOAD,
                &[string(CHANNEL), string(&frame)].concat(),
            )
            .await?;
        }
        Ok(())
    }
}

pub async fn run_bot(
    cfg: BotRunConfig,
    cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
) -> Result<()> {
    let name = cfg.identity.username().to_owned();
    run_bot_for(&name, cfg, cancel, events).await
}

pub(crate) async fn run_bot_for(
    viewer_id: &str,
    cfg: BotRunConfig,
    mut cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
) -> Result<()> {
    let _ = events.send(BotEvent::Connecting);
    let io = tokio::select! {
        res = connect_play(&cfg, &events) => res?,
        _ = cancel.changed() => {
            let _ = events.send(BotEvent::Disconnected("Stopped by user".into()));
            return Ok(());
        }
    };

    let compression = io.compression;
    let enc = io.enc;
    let mut dec = io.dec;
    let (mut rx_half, tx_half) = io.socket.into_split();
    let mut writer = WireWriter {
        compression,
        enc,
        tx: tx_half,
    };

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<Result<Vec<u8>>>(256);
    tokio::spawn(async move {
        loop {
            let pkt = read_packet(&mut rx_half, compression, dec.as_mut()).await;
            let is_err = pkt.is_err();
            if pkt_tx.send(pkt).await.is_err() || is_err {
                break;
            }
        }
    });

    let mut state = WorkerState::new(viewer_id, &cfg, events.clone());
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = cancel.changed() => {
                let _ = events.send(BotEvent::Disconnected("Stopped by user".into()));
                return Ok(());
            }
            maybe_pkt = pkt_rx.recv() => {
                match maybe_pkt {
                    Some(Ok(pkt)) => state.handle_server_packet(&mut writer, pkt).await?,
                    Some(Err(e)) => return Err(e.context("play receive")),
                    None => bail!("server closed connection"),
                }
            }
            _ = tick.tick() => {
                state.on_tick(&mut writer).await?;
            }
        }
    }
}
