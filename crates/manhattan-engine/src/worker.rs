//! Autonomous Fleet v5 & Suite worker over Minecraft 26.3 (protocol 777).

use crate::crypto::{
    FleetSecret, fleet_bot_proof, format_uuid_no_dashes, join_mojang_session,
    minecraft_server_hash, minecraft_session_digest, offline_uuid, random_shared_secret,
    rsa_pkcs1_v15_encrypt,
};
use crate::entities::{EntityTracker, TrackedEntity};
use crate::fleet::{
    CHANNEL, MSG_WELCOME, PACKET_CHUNK, PacketReassembler, WelcomeBody, WorkGrant,
    chunk_report_msg, claim_work_msg, heartbeat_msg, hello_msg, phase_ack_msg,
};
use crate::inventory::{Inventory, SlotChoice, SlotOp, decode_login_entity_id};
use crate::movement::{self, Stepper, is_standable, look_at};
use crate::project::{Project, SectionWork, resolve_section_work};
use crate::protection::Protection;
use crate::protocol::{
    CB_ADD_ENTITY, CB_BLOCK_CHANGED_ACK, CB_BLOCK_UPDATE, CB_CHUNK_BATCH_FINISHED,
    CB_CONTAINER_CLOSE, CB_CONTAINER_SET_CONTENT, CB_CONTAINER_SET_SLOT, CB_CUSTOM_PAYLOAD,
    CB_DAMAGE_EVENT, CB_DISCONNECT, CB_ENTITY_POSITION_SYNC, CB_EXPLODE, CB_FORGET_LEVEL_CHUNK,
    CB_KEEP_ALIVE, CB_LEVEL_CHUNK_WITH_LIGHT, CB_LOGIN, CB_MOVE_ENTITY_POS, CB_MOVE_ENTITY_POS_ROT,
    CB_OPEN_SCREEN, CB_PING, CB_PLAYER_POSITION, CB_REMOVE_ENTITIES, CB_REMOVE_MOB_EFFECT,
    CB_RESPAWN, CB_SECTION_BLOCKS_UPDATE, CB_SET_ENTITY_DATA, CB_SET_HEALTH, CB_SET_HELD_SLOT,
    CB_SET_PASSENGERS, CB_SET_PLAYER_INVENTORY, CB_SET_TIME, CB_TAKE_ITEM_ENTITY,
    CB_TELEPORT_ENTITY, CB_UPDATE_MOB_EFFECT, Direction, PROTOCOL, PlayerActionKind, Pose,
    SB_ACCEPT_TELEPORTATION, SB_ATTACK, SB_CHUNK_BATCH_RECEIVED, SB_CLIENT_COMMAND,
    SB_CLIENT_TICK_END, SB_CONTAINER_CLICK, SB_CONTAINER_CLOSE, SB_CUSTOM_PAYLOAD, SB_KEEP_ALIVE,
    SB_MOVE_PLAYER_POS, SB_MOVE_PLAYER_POS_ROT, SB_MOVE_PLAYER_ROT, SB_MOVE_PLAYER_STATUS_ONLY,
    SB_PLAYER_ACTION, SB_PLAYER_COMMAND, SB_PLAYER_INPUT, SB_PLAYER_LOADED, SB_PONG, SB_PUNCH,
    SB_SET_CARRIED_ITEM, SB_USE_ITEM, SB_USE_ITEM_ON, encode_attack, encode_container_close,
    encode_container_quick_move, encode_container_swap, encode_move_pos, encode_move_pos_rot,
    encode_move_rot, encode_move_status, encode_player_action, encode_player_command,
    encode_player_input, encode_resync, encode_set_carried_item, encode_swap_to_hotbar,
    encode_use_item, encode_use_item_on,
};
use crate::registry;
use crate::wire::{
    Wire, byte_array, encode_packet, num, read_bool, read_byte_array, read_bytes, read_f32,
    read_i16, read_i32, read_packet, read_u8, read_u64, string, text, var,
};
use crate::work::{Action, Assignment, Box3, Lock, World as WorkWorld};
use crate::world::World;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// A bot registered with one server's Fleet mod: no Minecraft account, proves a shared secret.
    Fleet {
        username: String,
        secret: FleetSecret,
    },
}

impl BotIdentity {
    pub fn username(&self) -> &str {
        match self {
            Self::Offline { username }
            | Self::Online { username, .. }
            | Self::Fleet { username, .. } => username,
        }
    }

    pub fn uuid_bytes(&self) -> [u8; 16] {
        match self {
            Self::Offline { username } | Self::Fleet { username, .. } => offline_uuid(username),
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
    /// The connection dropped; the bot joins again after `delay_secs`.
    Reconnecting {
        reason: String,
        attempt: u32,
        delay_secs: u64,
    },
    Disconnected(String),
}

mod base;
mod blocks;
mod combat;
mod fill;
mod jobs;
mod lease;
mod mine;
mod packets;
mod suite;
mod survival;
mod targets;
#[cfg(test)]
mod tests;
mod travel;
mod tunnel;

use targets::*;

pub const SUITE_CHANNEL: &str = "manhattan:suite";

// Match Java UUID.nameUUIDFromBytes for offline profiles.
pub fn offline_id(name: &str) -> Vec<u8> {
    crate::crypto::offline_uuid(name).to_vec()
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

fn skip_nbt_payload(tag_type: u8, b: &mut &[u8]) -> Result<()> {
    match tag_type {
        0 => {}
        1 => {
            let _ = read_u8(b)?;
        }
        2 => {
            let _ = read_i16(b)?;
        }
        3 | 5 => {
            let _ = read_i32(b)?;
        }
        4 | 6 => {
            let _ = read_u64(b)?;
        }
        7 => {
            let len = read_i32(b)?.max(0) as usize;
            let _ = read_bytes(b, len)?;
        }
        8 => {
            let len = u16::from_be_bytes(read_bytes(b, 2)?.try_into()?) as usize;
            let _ = read_bytes(b, len)?;
        }
        9 => {
            let elem = read_u8(b)?;
            let len = read_i32(b)?.max(0) as usize;
            for _ in 0..len {
                skip_nbt_payload(elem, b)?;
            }
        }
        10 => loop {
            let t = read_u8(b)?;
            if t == 0 {
                break;
            }
            let nlen = u16::from_be_bytes(read_bytes(b, 2)?.try_into()?) as usize;
            let _ = read_bytes(b, nlen)?;
            skip_nbt_payload(t, b)?;
        },
        11 => {
            let len = read_i32(b)?.max(0) as usize;
            let _ = read_bytes(b, len * 4)?;
        }
        12 => {
            let len = read_i32(b)?.max(0) as usize;
            let _ = read_bytes(b, len * 8)?;
        }
        other => bail!("unknown NBT tag type {other}"),
    }
    Ok(())
}

fn parse_efficiency_registry_packet(mut b: &[u8]) -> Option<usize> {
    let reg = text(&mut b).ok()?;
    if reg != "minecraft:enchantment" {
        return None;
    }
    let count = num(&mut b).ok()?;
    for idx in 0..count {
        let entry = text(&mut b).ok()?;
        if entry == "minecraft:efficiency" {
            return Some(idx);
        }
        let has_nbt = read_u8(&mut b).ok()?;
        if has_nbt != 0 {
            let t = read_u8(&mut b).ok()?;
            if t != 0 {
                skip_nbt_payload(t, &mut b).ok()?;
            }
        }
    }
    None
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

const BOT_LOGIN_CHANNEL: &str = "manhattan:bot_login";

/// Answers the Fleet mod's login challenge: one version byte, then a 32-byte nonce.
fn bot_login_answer(
    secret: &FleetSecret,
    username: &str,
    session_digest: &[u8; 20],
    challenge: &[u8],
) -> Result<[u8; 32]> {
    let (&version, nonce) = challenge
        .split_first()
        .context("empty bot login challenge")?;
    ensure!(
        version == 1,
        "the server uses bot login version {version}; update the launcher"
    );
    let nonce = nonce.try_into().context("bad bot login challenge")?;
    fleet_bot_proof(secret, username, nonce, session_digest)
}

async fn connect_play(
    cfg: &BotRunConfig,
    events: &mpsc::UnboundedSender<BotEvent>,
) -> Result<(Wire, Option<usize>)> {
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

    // For Fleet bots: this connection's digest once it is encrypted, and whether the server asked for the proof.
    let mut session_digest = None;
    let mut proof_sent = false;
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
                    if matches!(cfg.identity, BotIdentity::Fleet { .. }) {
                        bail!(
                            "The server does not know {username} as a Fleet bot: bot login is off there, or this bot is not registered"
                        );
                    }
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
                session_digest = Some(minecraft_session_digest(
                    server_id,
                    &shared_secret,
                    public_key,
                ));
            }
            2 => {
                if matches!(cfg.identity, BotIdentity::Fleet { .. }) && !proof_sent {
                    bail!(
                        "The server let {username} in without the Fleet bot check; not joining, it may not be the right server"
                    );
                }
                io.send(3, &[]).await?;
                break;
            }
            3 => io.compression = Some(num(&mut b)?),
            4 => {
                let query = num(&mut b)?;
                let channel = text(&mut b)?;
                let answer = match &cfg.identity {
                    BotIdentity::Fleet { secret, .. } if channel == BOT_LOGIN_CHANNEL => {
                        let digest = session_digest.as_ref().context(
                            "the server asked for the Fleet bot proof without encryption",
                        )?;
                        proof_sent = true;
                        let proof = bot_login_answer(secret, username, digest, b)?;
                        [&[1], proof.as_slice()].concat()
                    }
                    _ => vec![0],
                };
                io.send(2, &[var(query), answer].concat()).await?;
            }
            5 => io.send(4, &[b, &[0]].concat()).await?,
            id => bail!("unexpected login packet {id}"),
        }
    }

    // Send ClientInformation so the server uses VIEW_DISTANCE instead of clamping to 2.
    io.send(
        0,
        &[
            crate::wire::string("en_us"),
            vec![view_distance()],
            var(0),
            vec![1, 0x7f],
            var(1),
            vec![0, 1],
            var(0),
        ]
        .concat(),
    )
    .await?;
    let mut efficiency_id = None;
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
            7 => {
                if let Some(id) = parse_efficiency_registry_packet(b) {
                    efficiency_id = Some(id);
                }
            }
            15 => io.send(7, &[0]).await?,
            20 => bail!("server requires code of conduct acceptance"),
            _ => {}
        }
    }
    Ok((io, efficiency_id))
}

/// Chunk radius asked of the server (it sends at most its own view-distance)
/// (the server loads and sends the chunks round every bot that runs past: with 8, 64 bots on their way to a trench held it
/// up for seconds, and the job took 113 s instead of 105)
fn view_distance() -> u8 {
    static VIEW: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *VIEW.get_or_init(|| {
        std::env::var("MANHATTAN_VIEW")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5)
            .clamp(3, 12)
    })
}

struct ActiveLease {
    job_id: String,
    project_hash: String,
    chunk_key: String,
    kind: String,
    lease_epoch: i64,
    assignment: Assignment,
    boxes: Vec<Box3>,
    skipped: HashSet<(i32, i32, i32)>,
    /// Fluid cells this lease gave up plugging (no support, no blocks, or not reached in time).
    plug_given_up: HashSet<(i32, i32, i32)>,
    /// The fluid cell being plugged and the tick the bot started on it.
    plug_chase: Option<((i32, i32, i32), u64)>,
    /// Blocks somebody stands on high up, in `skipped` until then.
    spared: HashMap<(i32, i32, i32), u64>,
    /// Since when nothing but the bot's own blocks is left of it.
    own_since: Option<u64>,
    /// Where the bot is headed (x, z) while the section is far off.
    aim: Option<(i32, i32)>,
    /// It has come near: `aim` stays off until it is well away again.
    near: bool,
    /// The block the bot travels to.
    heading: Option<(i32, i32, i32)>,
    /// Sources plugged further than a block outside the boxes.
    plugged_out: HashSet<(i32, i32, i32)>,
    /// The tick the lease was granted.
    started_tick: u64,
    /// The tick of the last 'held 60 s' skip.
    held_skip_tick: u64,
    /// The tick a block of the section was last mined (or a fluid cell plugged).
    progress_tick: u64,
    /// On the way: the best distance to the section so far and when it got 8 closer.
    travel_best: (f64, u64),
    /// Travelling to a far section with work: work starts within 12 of a box, travel again past 20.
    travelling: bool,
    /// Optional target block name from `TaskSpec.block`.
    block: Option<String>,
    /// Optional target block list from `TaskSpec.mine_blocks`.
    mine_blocks: Vec<String>,
    /// The state of a job that is not digging (see `jobs`).
    job: jobs::JobState,
    /// Fetching the drops once the section is dug.
    collect: Collect,
    /// A section of a tunnel (see `tunnel`).
    tunnel: Option<tunnel::TunnelWork>,
}

/// Fetching a section's drops: at most two minutes between two unloads, ten seconds without a pickup, four unloads.
const COLLECT_TICKS: u64 = 2400;
const COLLECT_IDLE_TICKS: u64 = 200;
const COLLECT_TRIPS: u8 = 4;

/// Where a bot stands in fetching its section's drops.
#[derive(Default)]
struct Collect {
    /// the tick it began, or began again after an unload
    since: u64,
    /// item entities in sight, and when that count last changed
    items: usize,
    progress: u64,
    item: Option<i32>,
    given_up: HashSet<i32>,
    trips: u8,
    /// where it left for the chests, and until when it walks back there
    back: Option<((i32, i32, i32), u64)>,
    /// a section taken over from another bot was visited for the drops that one left
    visited: bool,
    /// times it climbed out of a hole for them
    climbs: u8,
    /// where it last gave drops up, and how often in a row from there
    stuck: ((i32, i32, i32), u8),
    done: bool,
}

/// A drop of the section: in the box, up to two blocks beside it, or fallen a little below it.
fn drop_belongs(b: &Box3, at: [f64; 3]) -> bool {
    let (x, y, z) = (
        at[0].floor() as i32,
        at[1].floor() as i32,
        at[2].floor() as i32,
    );
    (b.x - 2..=b.east + 2).contains(&x)
        && (b.z - 2..=b.south + 2).contains(&z)
        && (b.y - 4..=b.top + 2).contains(&y)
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
    /// ends at 70 % and counts as gone at once (Worker::hurried)
    hurried: bool,
    pos: (i32, i32, i32),
    started_tick: u64,
    expected_ticks: u64,
    last_swing_tick: u64,
    stop_sent: bool,
    /// how often the stop went out again, and when it last did
    again: (u8, u64),
    /// the server's game time at the start (as of its last word on it, one a second)
    game: i64,
    /// sequence of the last action sent for this break
    seq: i32,
    retries: u8,
    had_falling_above: bool,
}

/// A dig the server has not confirmed yet: its cell already reads as air here.
struct GoneAhead {
    pos: (i32, i32, i32),
    state: u32,
    seq: i32,
    sent_tick: u64,
    acked: Option<u64>,
    /// ticks a full dig takes: one stopped too early goes on by itself on the server until then
    full: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SuiteMonitors {
    #[serde(default)]
    eat_below: Option<i32>,
    #[serde(default)]
    defend_radius: Option<f64>,
    #[serde(default)]
    #[allow(dead_code)]
    escape: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct SchemCell {
    x: i32,
    y: i32,
    z: i32,
    block: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SuiteStep {
    ClearArea {
        boxes: Vec<Box3>,
        #[serde(default)]
        excluded: Vec<Box3>,
        /// The script's protect() boxes: no dig of any kind goes there, the ways to a target included.
        #[serde(default)]
        kept: Vec<Box3>,
        #[serde(default)]
        seal: bool,
    },
    FillWater {
        boxes: Vec<Box3>,
        #[serde(default)]
        block: Option<String>,
        #[serde(default)]
        supply_chest: Option<[i32; 3]>,
    },
    MineBlocks {
        boxes: Vec<Box3>,
        names: Vec<String>,
    },
    ClearTrees {
        boxes: Vec<Box3>,
    },
    SchemBuild {
        blocks: Vec<SchemCell>,
        #[serde(default)]
        fix_mode: bool,
    },
    Dump {
        chests: Vec<[i32; 3]>,
        #[serde(default)]
        ignore_full: bool,
    },
    Take {
        chests: Vec<[i32; 3]>,
        item: String,
        amount: u32,
        #[serde(default)]
        upto: bool,
    },
    Eat,
    Defend {
        #[serde(default = "default_defend_radius")]
        radius: f64,
    },
    Goto {
        target: [i32; 3],
        #[serde(default = "default_radius")]
        radius: f64,
        #[serde(default)]
        ignore_y: bool,
        #[serde(default = "default_true")]
        allow_pillar: bool,
        #[serde(default = "default_true")]
        allow_bridge: bool,
    },
    ClimbColumn {
        x: i32,
        z: i32,
        target_y: i32,
    },
    Pickup,
    Wait {
        ticks: u64,
    },
}

fn default_radius() -> f64 {
    1.5
}

fn default_defend_radius() -> f64 {
    16.0
}

fn default_true() -> bool {
    true
}

struct ActiveSuiteRun {
    case_id: String,
    steps: VecDeque<SuiteStep>,
    monitors: SuiteMonitors,
    skipped: HashSet<(i32, i32, i32)>,
    /// the mine step's current target, kept while it is there to mine
    mine_target: Option<(i32, i32, i32)>,
    /// tick when the clear step first found nothing left; it ends only if nothing turned up 30 ticks later
    clear_empty_since: Option<u64>,
    /// the server's tick count at that time
    clear_empty_game: i64,
    /// nothing left to dig since, whatever the end of the clear still waits for
    clear_idle_since: Option<u64>,
    /// skipped blocks get one more try once nothing else is left (the bot stands elsewhere by then)
    skip_retried: bool,
    plugged_fluids: HashSet<(i32, i32, i32)>,
    /// how often the end of a sealing clear was put off for fluid still in or at the area
    seal_rounds: u8,
    wait_until_tick: u64,
    step_started_tick: u64,
    start_pos: [f64; 3],
    blocks_moved: u64,
    deaths: u32,
    pillar_wait_until: u64,
    last_pillar_y: Option<i32>,
    mined_positions: Vec<(i32, i32, i32)>,
    pickup_wait_until: u64,
    pickup_target_started: u64,
    /// Item entities pickup could not get to.
    ignored_items: HashSet<i32>,
    /// The drop the pickup step is walking to.
    pickup_item: Option<i32>,
    tried_water: bool,
    water_wait_until: u64,
    /// goto's closest distance so far and the tick it was reached: no progress for 10 s forces a fallback
    goto_best: f64,
    goto_best_tick: u64,
    /// walking a whole way found by the wide search of find_detour, how many it has found, and when to look again
    detour: bool,
    detours: u8,
    detour_after: u64,
    eating_until_tick: u64,
    eating_start_food: i32,
    eating_cooldown_until: u64,
    last_attack_tick: u64,
    kiting_until_tick: u64,
    defend_clear_ticks: u8,
    chest_idx: usize,
    chest_open_sent_tick: u64,
    chest_click_cooldown_until: u64,
    /// the slot a dump clicks, and since when
    /// a fill found no block to place since the tick
    no_blocks_since: Option<u64>,
    /// a goto stands at its target: the sequence number the server has to answer, sent at the tick
    arrived: Option<(i32, u64)>,
    /// since when the bot is within a goto's radius
    inside_since: Option<u64>,
    /// drops tracked during a pickup, and when that number changed last
    pickup_items_left: Option<(usize, u64)>,
    last_dump_slot: Option<(i16, u64)>,
    take_start_count: Option<u32>,
    /// dumpable items when the dump step started: a dump that put nothing away fails, one that filled the chest does not
    dump_start_count: Option<u32>,
    scaffolds_placed: Vec<(i32, i32, i32)>,
}

#[derive(Debug)]
enum PlaceOutcome {
    Placed,
    Cooldown,
    NeedJumpWait,
    TooFar,
    NoSupport,
    NoBlocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigResult {
    Breaking,
    Done,
    Unbreakable,
    OutOfReach,
    /// Fluid beside or over it (fleet work only): left until the fluid is plugged.
    Wet,
}

#[path = "spectator.rs"]
mod spectator;

struct WorkerState {
    viewer: spectator::Spectator,
    events: mpsc::UnboundedSender<BotEvent>,
    mode: EngineMode,
    tags: Vec<String>,
    name: String,
    /// Server and bot: what the blocks it left standing are remembered by.
    home: String,
    entity_id: i32,
    pose: Pose,
    world: World,
    entities: EntityTracker,
    stepper: Stepper,
    inv: Inventory,
    reassembler: PacketReassembler,
    locks: Protection,
    lock_boxes: Vec<Lock>,
    work_world: WorkWorld,
    /// Lease work: walking to a spot with clear targets in reach (see find_reach_spot_path) until this tick.
    reach_walk_until: u64,
    /// The reach walk's goal is a pillar spot: (column x, z, the target), climbed at once on arrival.
    reach_pillar: Option<(i32, i32, (i32, i32, i32))>,
    /// on its way out from under a roof it may not break: the pillar's column, the cell to step off to, and until when
    climb_out: Option<((i32, i32), (i32, i32, i32), u64)>,
    /// Stepping aside out of a crowd of this Engine's bots until this tick.
    uncrowd_until: u64,
    /// The block the reach search's spot reaches: the lease's next target while it stands.
    reach_goal: Option<(i32, i32, i32)>,
    /// The last reach walk: where to, the section's progress then, and how often in a row.
    reach_again: ((i32, i32, i32), u64, u8),
    /// The target it keeps until this tick, whatever else comes nearer on the way.
    hold_target: Option<((i32, i32, i32), u64)>,
    /// Its own block it is on the way to take down.
    own_target: Option<(i32, i32, i32)>,
    /// Until this tick a plug cell with no way to it is not waited for: the last one had none either.
    plug_far_until: u64,
    /// The next try to get out of a pool beside the job, and whether it is on its way out.
    ashore_until: u64,
    ashore_walk: bool,
    /// the block it may dig though its own water is beside it (see `only_own_water`)
    wade: Option<(i32, i32, i32)>,
    /// The climb's highest feet y and the tick it got there.
    reach_pillar_rise: (i32, u64),
    /// The reach search found nothing while the bot stood on a block it placed (a pillar top).
    reach_on_own_pillar: bool,
    /// Lease clear: the target and the tick it was first picked (a target held 60 s is skipped).
    target_since: Option<((i32, i32, i32), u64)>,
    /// Lease clear: where the bot last moved a block or more, and when (the no-movement watchdog).
    moved_at: ([f64; 3], u64),
    /// No reach search before this tick (the last one found nothing, or one is being walked).
    reach_search_after: u64,
    health: f32,
    food: i32,
    air_supply: i32,
    /// Air the way up from where it dives takes, and when that was looked at.
    air_need: (u64, i64),
    /// the server's LivingEntity flags for this bot: 0x01 = using an item
    living_flags: u8,
    /// eats in a row the server did not start (the next goes 30 s later)
    eat_fail: u8,
    /// lease work eating: until when, the food it started at, and no new eat before `lease_eat_cd`
    lease_eat_until: u64,
    /// this bot runs suite cases, no jobs
    suite_bot: bool,
    /// Until then a suite bot whose case just ended starts no fight: the server still looks where it stands.
    suite_rest_until: u64,
    lease_eat_start: i32,
    lease_eat_cd: u64,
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
    /// Last tick a dig target was being mined.
    last_dig_tick: u64,
    /// The out-of-reach target being chased, the closest we got to it and when: no progress for 5 s brings
    /// the fallbacks, for 22.5 s a skip.
    chase: Option<((i32, i32, i32), f64, u64)>,
    /// tick a fallback path (path_target None) was first seen in a goto: such a path gets 80 ticks
    fallback_path_since: Option<u64>,
    /// block y of the feet when last on the ground (or in water): mid-jump block_pos reads a block high
    ground_y: i32,
    /// attack cooldown outside a suite case (lease work)
    lease_attack_tick: u64,
    /// Stepping back from a creeper just hit, until this tick.
    kite_until: u64,
    /// the hostile that hurt this bot last and when (damage event): it is fought out to 32 blocks
    hurt_by: Option<(i32, u64)>,
    /// mobs the bot could neither reach nor shoot: left alone until this tick (a bot in the trench walked
    /// under a skeleton on the rim it could not reach and was shot dead there)
    mob_skip: HashMap<i32, u64>,
    /// Until then no mob behind a wall is fought: one was given up on there.
    walled_until: u64,
    /// Ticks in a row it has gone for mobs out of reach behind a wall, whichever they were, and the last of them.
    walled: (u64, u64),
    /// Keeping away from a creeper until this tick.
    creeper_until: u64,
    /// the mob being fought: id, since when, the closest it came, and when
    fight: Option<(i32, u64, f64, u64)>,
    /// a drawn bow: aimed at this mob since this tick
    bow_draw: Option<(i32, u64)>,
    /// No shooting until this tick: another bot stood in the line of fire.
    bow_off_until: u64,
    /// The shield in the other hand is up.
    shield_up: bool,
    /// arrows let go at the fought mob since it was last hurt (a bot shot one pillager 128 times into the
    /// ground at the same aim and was shot dead meanwhile)
    shots_since_hit: u32,
    /// low on health under an archer it cannot hit: walking away until this tick
    flee_until: u64,
    /// Nowhere to flee to: it fights until then.
    stand_until: u64,
    /// water steps tried at one cell without a block placed; none until the tick after (a bot in shallow
    /// water under a low roof waited 9 minutes for a jump it had no room for)
    water_step_tries: ((i32, i32, i32), u32),
    water_step_off_until: u64,
    /// the job's base (chests and areas to restock from and dump into, survival settings), by project hash
    base: Option<(String, std::sync::Arc<BasePlan>)>,
    /// a base trip under way (dump, then tools and food, then scaffold blocks)
    trip: Option<Trip>,
    /// kinds a trip found none of: they start no trip until this tick
    trip_unmet_until: HashMap<String, u64>,
    /// how long the last fruitless trip for a kind put off the next one
    trip_unmet_wait: HashMap<String, u64>,
    /// when a chest was last asked open outside a suite case
    lease_chest_open_tick: u64,
    /// the bed that was right-clicked for the respawn point: (bed, clicks sent, tick of the last click, since)
    spawn_bed: Option<SpawnBed>,
    /// the overworld clock's total ticks at the last time packet, and the tick the packet came
    clock: Option<(i64, u64)>,
    /// lying in a bed until this tick (a click at night, the server skips the night when it takes)
    sleep_until: u64,
    /// beds tried tonight, and the night they belong to (the day number of the clock)
    sleep_tries: (u32, i64),
    /// the night's number and the tick this bot began to go to bed that night
    sleep_since: (i64, u64),
    /// chunk batches the server finished (each acknowledged)
    chunk_batches: u64,
    /// failed break attempts per block; kept when the bot switches targets in between (a target that
    /// flipped back and forth restarted the count, and a block was retried 161 times)
    break_failures: HashMap<(i32, i32, i32), u8>,
    /// MANHATTAN_TRACE set: the 100-tick debug events (unstick, goto_work) every tick
    trace: bool,
    /// MANHATTAN_TRACE_CLICKS (or MANHATTAN_TRACE) set: every placement, its answer and every dig started
    trace_clicks: bool,
    /// A pillar jump is under way until this tick: no new break starts, so the block goes under the feet.
    pillar_jump_until: u64,
    /// The last pillar block was just placed: the chase it is for places the next one at once until then.
    pillar_next_until: u64,
    /// How often in a row the server refused a block in a cell, and when last (see `refused_here`).
    refused_at: HashMap<(i32, i32, i32), (u32, u64)>,
    /// Where the bot has been standing on its section, and for how many ticks with nothing done.
    still: ([f64; 3], u32),
    /// The section it goes to from straight above: the caves toward it led nowhere, and it has climbed out of them.
    from_above: Option<(i32, i32, i32)>,
    /// Out of blocks and after drops: since when, and when last.
    drop_chase: (u64, u64),
    /// Short of air on a dive: up until it is back.
    surfacing: bool,
    /// The block over a bot that others closed in while they filled: it may dig it (`break_out`).
    way_up: Option<(i32, i32, i32)>,
    /// The bridge block just placed, and until when the chase it is for keeps its target and steps onto it.
    bridge_step: Option<((i32, i32, i32), u64)>,
    /// blocks this bot placed (pillars, steps): taken down before a lease is reported, so a pillar built from
    /// a finished section below does not stay in the cut (the trench ended DONE with dirt columns standing)
    /// climbing or digging its way out until this tick (`climb_wait`)
    climb_until: u64,
    /// the beds tried tonight and the one it is on its way to
    sleep_beds: (Vec<[i32; 3]>, Option<[i32; 3]>),
    /// What the job under way needs from the base's chests, beside the tools and keep blocks.
    job_need: Vec<(String, u32)>,
    /// `first_load` of the last section taken: a trip before the next one brings as much.
    last_load: Vec<(String, u32)>,
    /// The tunnel the last section was in, while the bot may still stand in it, and since when.
    left_tunnel: Option<(Vec<Box3>, u64)>,
    /// In a strip mine: the way from its entrance to where the bot is (empty: outside).
    mine_way: Vec<(i32, i32, i32)>,
    /// It dug in a strip mine and has not emptied its pockets since.
    mine_haul: bool,
    /// Since when it is on its way to the next cell of it.
    mine_leg: ((i32, i32, i32), u64),
    /// When it last walked on it.
    mine_leg_at: u64,
    /// Where it got to no section from, and how often in a row.
    stranded: Option<((i32, i32, i32), u32)>,
    /// Until then it asks for no work.
    rest_until: u64,
    /// Lease clear: pillar blocks the bot stands on, the column it may ride down when stuck on top.
    pillar_cells: HashSet<(i32, i32, i32)>,
    /// Server position corrections received (debug).
    teleports: u32,
    /// What the last movement packets told the server, and ticks since a position went out.
    sent_pos: Option<[f64; 3]>,
    sent_rot: Option<[f32; 2]>,
    sent_flags: Option<(bool, bool)>,
    pos_reminder: u32,
    active_suite: Option<ActiveSuiteRun>,
    pending_claim: Option<String>,
    pending_report: Option<PendingReport>,
    pending_break: Option<PendingBreak>,
    gone_ahead: Vec<GoneAhead>,
    /// A dig ended or a block was placed this tick: there is time for the next one in it.
    acted_now: bool,
    /// The last placement the server has answered with what is in the cell (it does so at once, the ack comes a tick later).
    told_seq: i32,
    /// Clicks under way that change slots: sequence number, when, what.
    slot_ops: Vec<(i32, u64, SlotOp)>,
    /// The neighbour the next block is placed against (none: whichever holds it).
    click_on: Option<((i32, i32, i32), Direction)>,
    /// following the way to air (drown_guard)
    to_air: bool,
    dry: jobs::DryWay,
    /// Placements the server refused in a row.
    refused_run: u32,
    path_target: Option<(i32, i32, i32)>,
    repath_cooldown_until: u64,
    /// the last walk search toward this target fell short: the next gets WIDE_NODES
    walk_short: Option<(i32, i32, i32)>,
    place_cooldown_until: u64,
    /// where the bot last looked for a way out of lava, and when it looks again
    lava_exit: Option<((i32, i32, i32), u64)>,
    /// the last block action the server acknowledged, and when
    acked_seq: i32,
    /// the tick of the last packet from the server
    heard_tick: u64,
    /// blocks a refused dig put back into the world, and when
    put_back: VecDeque<((i32, i32, i32), u64)>,
    /// the last positions sent, with their ticks (for the disconnected event)
    moves: VecDeque<(u64, [f64; 3], bool)>,
    /// The last 60 of them, and where it last stood: what led to a fall.
    fall_log: VecDeque<(u64, [f64; 3], bool)>,
    /// See forget_dug_blocks.
    dug_own: HashSet<(i32, i32, i32)>,
    stood: [f64; 3],
    /// Since when it tries to jump onto a finished edge, and when it last did.
    edge_jump: (u64, u64),
    /// until then a clear digs what is in reach, whatever its layer
    layers_off_until: u64,
    /// when the last bridge block was placed (sneaking)
    sneak_tick: u64,
    /// the cell the last way out of a crowd led from, and how often in a row
    uncrowd_from: ((i32, i32, i32), u32),
    /// the tick of the last teleport answered, and the answer to one that came in the same tick
    accept_tick: Option<u64>,
    late_accept: Option<Vec<u8>>,
    /// the last click on a stack to take: how many of the item were taken by then, and the tick
    take_click: Option<(u32, u64)>,
    /// ticks in a row spent waiting for the server to catch up with the moves
    held_ticks: u64,
    /// the last tick with a path to walk or a block being dug
    busy_tick: u64,
    /// the server's own tick count, as it last said (every 20 of its ticks)
    game_time: i64,
    lead: Lead,
    acked_tick: u64,
    /// The use that began the bite under way, and when the server answered it.
    eat_seq: i32,
    eat_acked: Option<u64>,
    /// placements the server has not acknowledged yet (see settle_placements)
    pending_places: Vec<PendingPlace>,
    settle_until_tick: u64,
    sneaking: bool,
    claim_serial: u32,
    completed_chunks: u32,
    seen_active_job: bool,
    server_has_active_jobs: bool,
    idle_streak: u32,
    /// The tick its last section was taken off its hands.
    section_over: u64,
    next_claim: Instant,
    next_heartbeat: Instant,
    last_pos: Option<[f64; 3]>,
    dist_accum: f64,
    done: bool,
    ledger: crate::ledger::Ledger,
    /// What the tick under way went to, where only the step that took it knows (see `activity`).
    act: Option<&'static str>,
    /// Tick of the last block click sent.
    last_place_tick: u64,
    /// The fight under way, for its `fight` event at the end.
    bout: Option<Bout>,
}

/// One fight with one mob, from the first tick it is the bot's target.
struct Bout {
    id: i32,
    mob: &'static str,
    since: u64,
    /// The mob was last hurt (by anyone) at this tick.
    mob_hurt: Option<u64>,
    health_lost: f32,
}

impl WorkerState {
    fn emit(&self, ev: BotEvent) {
        let _ = self.events.send(ev);
    }

    fn new(
        viewer_id: &str,
        cfg: &BotRunConfig,
        efficiency_ench_id: Option<usize>,
        events: mpsc::UnboundedSender<BotEvent>,
    ) -> Self {
        let now = Instant::now();
        Self {
            ledger: crate::ledger::Ledger::new(cfg.identity.username()),
            act: None,
            last_place_tick: 0,
            bout: None,
            viewer: spectator::Spectator::new(viewer_id),
            events,
            mode: cfg.mode,
            tags: cfg.tags.clone(),
            name: cfg.identity.username().to_owned(),
            home: format!("{}:{}/{}", cfg.host, cfg.port, cfg.identity.username()),
            entity_id: 0,
            pose: Pose::default(),
            world: World::default(),
            entities: EntityTracker::default(),
            stepper: Stepper::default(),
            inv: Inventory {
                efficiency_ench_id,
                ..Default::default()
            },
            reassembler: PacketReassembler::default(),
            locks: Protection::empty(),
            lock_boxes: Vec::new(),
            work_world: WorkWorld::new("local", "minecraft:overworld").unwrap(),
            reach_walk_until: 0,
            target_since: None,
            reach_on_own_pillar: false,
            reach_pillar: None,
            climb_out: None,
            uncrowd_until: 0,
            reach_goal: None,
            reach_again: ((i32::MIN, 0, 0), 0, 0),
            hold_target: None,
            own_target: None,
            plug_far_until: 0,
            ashore_until: 0,
            ashore_walk: false,
            wade: None,
            reach_pillar_rise: (i32::MIN, 0),
            moved_at: ([0.0; 3], 0),
            reach_search_after: 0,
            health: 20.0,
            food: 20,
            air_supply: 300,
            air_need: (0, 0),
            living_flags: 0,
            eat_fail: 0,
            lease_eat_until: 0,
            suite_bot: false,
            suite_rest_until: 0,
            lease_eat_start: 0,
            lease_eat_cd: 0,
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
            last_dig_tick: 0,
            chase: None,
            fallback_path_since: None,
            ground_y: i32::MIN,
            lease_attack_tick: 0,
            kite_until: 0,
            hurt_by: None,
            mob_skip: HashMap::new(),
            walled_until: 0,
            walled: (0, 0),
            creeper_until: 0,
            fight: None,
            bow_draw: None,
            bow_off_until: 0,
            shield_up: false,
            shots_since_hit: 0,
            flee_until: 0,
            stand_until: 0,
            water_step_tries: ((0, i32::MIN, 0), 0),
            water_step_off_until: 0,
            base: None,
            trip: None,
            trip_unmet_until: HashMap::new(),
            trip_unmet_wait: HashMap::new(),
            lease_chest_open_tick: 0,
            spawn_bed: None,
            clock: None,
            sleep_until: 0,
            sleep_tries: (0, -1),
            sleep_since: (-1, 0),
            chunk_batches: 0,
            break_failures: HashMap::new(),
            trace: std::env::var_os("MANHATTAN_TRACE").is_some(),
            trace_clicks: std::env::var_os("MANHATTAN_TRACE")
                .or_else(|| std::env::var_os("MANHATTAN_TRACE_CLICKS"))
                .is_some(),
            pillar_jump_until: 0,
            pillar_next_until: 0,
            refused_at: HashMap::new(),
            still: ([0.0; 3], 0),
            from_above: None,
            drop_chase: (0, 0),
            surfacing: false,
            way_up: None,
            bridge_step: None,
            climb_until: 0,
            sleep_beds: (Vec::new(), None),
            left_tunnel: None,
            mine_way: Vec::new(),
            mine_haul: false,
            mine_leg: ((0, 0, 0), 0),
            mine_leg_at: 0,
            stranded: None,
            rest_until: 0,
            job_need: Vec::new(),
            last_load: Vec::new(),
            pillar_cells: HashSet::new(),
            teleports: 0,
            sent_pos: None,
            sent_rot: None,
            sent_flags: None,
            pos_reminder: 0,
            active_suite: None,
            pending_claim: None,
            pending_report: None,
            pending_break: None,
            gone_ahead: Vec::new(),
            acted_now: false,
            told_seq: 0,
            slot_ops: Vec::new(),
            click_on: None,
            to_air: false,
            dry: jobs::DryWay::default(),
            refused_run: 0,
            path_target: None,
            walk_short: None,
            repath_cooldown_until: 0,
            place_cooldown_until: 0,
            lava_exit: None,
            acked_seq: 0,
            heard_tick: 0,
            game_time: 0,
            busy_tick: 0,
            held_ticks: 0,
            take_click: None,
            accept_tick: None,
            late_accept: None,
            layers_off_until: 0,
            sneak_tick: 0,
            uncrowd_from: ((0, 0, 0), 0),
            put_back: VecDeque::new(),
            moves: VecDeque::new(),
            dug_own: HashSet::new(),
            fall_log: VecDeque::new(),
            stood: [0.0, -1.0e9, 0.0],
            edge_jump: (0, 0),
            lead: Lead::default(),
            acked_tick: 0,
            eat_seq: 0,
            eat_acked: None,
            pending_places: Vec::new(),
            settle_until_tick: 0,
            sneaking: false,
            claim_serial: 0,
            completed_chunks: 0,
            seen_active_job: false,
            server_has_active_jobs: false,
            idle_streak: 0,
            section_over: 0,
            next_claim: now,
            next_heartbeat: now + Duration::from_secs(2),
            last_pos: None,
            dist_accum: 0.0,
            done: false,
        }
    }

    async fn set_sneak(&mut self, tx_wire: &mut WireWriter, shift: bool) -> Result<()> {
        if self.sneaking != shift {
            self.sneaking = shift;
            tx_wire
                .send(
                    SB_PLAYER_INPUT,
                    &encode_player_input(false, false, false, false, false, shift, false),
                )
                .await?;
        }
        Ok(())
    }

    async fn on_tick(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        self.act = None;
        let done = self.step_tick(tx_wire).await;
        self.follow_bout();
        let state = self.activity();
        let (job, section) = match (&self.active_lease, &self.active_suite) {
            (Some(l), _) => (l.job_id.as_str(), l.chunk_key.as_str()),
            (None, Some(s)) => ("suite", s.case_id.as_str()),
            _ => ("", ""),
        };
        self.ledger.tick(state, job, section);
        done
    }

    /// Starts and ends the record of a fight as the bot's target changes.
    fn follow_bout(&mut self) {
        let target = self.fight.map(|f| f.0);
        if self.bout.as_ref().map(|b| b.id) == target {
            return;
        }
        if let Some(b) = &self.bout {
            // the server only says that the mob is gone: hurt just before, it was killed
            let outcome = if self.entities.by_id.contains_key(&b.id) {
                "left"
            } else if b.mob_hurt.is_some_and(|t| self.tick_num <= t + 60) {
                "killed"
            } else {
                "gone"
            };
            self.end_bout(outcome);
        }
        if let Some(e) = target.and_then(|id| self.entities.by_id.get(&id)) {
            self.bout = Some(Bout {
                id: e.id,
                mob: e.name,
                since: self.tick_num,
                mob_hurt: None,
                health_lost: 0.0,
            });
        }
    }

    fn end_bout(&mut self, outcome: &str) {
        if let Some(b) = self.bout.take() {
            crate::ledger::emit(
                json!({"v":1,"event":"fight","worker":self.name,"mob":b.mob,"outcome":outcome,
                "health_lost":b.health_lost,"ticks":self.tick_num - b.since}),
            );
        }
    }

    /// The one thing this tick counts for in the ledger.
    fn activity(&self) -> &'static str {
        if !self.loaded || !self.welcome || !self.positioned {
            return "join";
        }
        if self.health <= 0.0 {
            return "dead";
        }
        if let Some(act) = self.act {
            return act;
        }
        if self.trip.is_some() {
            return if self.stepper.has_path() {
                "restock_walk"
            } else {
                "restock"
            };
        }
        if self.active_lease.is_none() && self.active_suite.is_none() {
            return if self.server_has_active_jobs {
                "wait_section"
            } else {
                "idle"
            };
        }
        if self.pending_break.is_some()
            || (self.last_dig_tick > 0 && self.tick_num <= self.last_dig_tick + 2)
        {
            return "dig";
        }
        if !self.pending_places.is_empty()
            || (self.last_place_tick > 0 && self.tick_num <= self.last_place_tick + 4)
        {
            return "place";
        }
        if self.stepper.has_path() {
            return "walk";
        }
        // on a section, and neither digging, placing nor going anywhere
        "stall"
    }

    async fn step_tick(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let _t = crate::prof::TICK.time();
        if !self.loaded || !self.welcome {
            return Ok(());
        }
        self.tick_num += 1;
        if let Ok(mut m) = bot_health().lock() {
            m.insert(self.name.clone(), self.health);
        }
        if let Ok(mut m) = bot_positions().lock() {
            m.insert(self.name.clone(), self.pose.xyz);
        }
        self.world.plug_only = None;
        if let Some(accept) = self.late_accept.take() {
            self.accept_tick = Some(self.tick_num);
            tx_wire.send(SB_ACCEPT_TELEPORTATION, &accept).await?;
        }
        let now = Instant::now();
        self.view_tick();
        if self.tick_num % 10 == 0 {
            self.emit(BotEvent::Position {
                x: self.pose.xyz[0],
                y: self.pose.xyz[1],
                z: self.pose.xyz[2],
            });
        }

        if let Some(prev) = self.last_pos {
            let d = ((self.pose.xyz[0] - prev[0]).powi(2)
                + (self.pose.xyz[1] - prev[1]).powi(2)
                + (self.pose.xyz[2] - prev[2]).powi(2))
            .sqrt();
            if d < 10.0 {
                self.dist_accum += d;
            }
        }
        self.last_pos = Some(self.pose.xyz);

        // Wait 2.5 s after initial PlayerLoaded so server setup (/tp + /give) settles cleanly.
        if self
            .loaded_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(2500))
        {
            return Ok(());
        }

        // Periodic Fleet heartbeat every 5 s
        if now >= self.next_heartbeat {
            let (job_id, chunk_key, epoch, phase, step) = match &self.active_lease {
                Some(l) => (
                    Some(l.job_id.as_str()),
                    Some(l.chunk_key.as_str()),
                    l.lease_epoch,
                    "WORKING",
                    l.kind.to_ascii_lowercase(),
                ),
                None => (None, None, 0, "IDLE", String::new()),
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
                    &step,
                ))
                .await?;
            self.next_heartbeat = now + Duration::from_secs(5);
        }

        if let Some(rep) = &mut self.pending_report {
            if now.duration_since(rep.last_sent) >= Duration::from_secs(3) {
                let msg = chunk_report_msg(
                    &rep.msg_id,
                    &rep.job_id,
                    &rep.chunk_key,
                    &rep.outcome,
                    &rep.reason,
                    rep.lease_epoch,
                    rep.claim_id.is_some(),
                    rep.claim_id.as_deref(),
                    rep.known_project_hash.as_deref(),
                );
                tx_wire.send_fleet(&msg).await?;
                rep.last_sent = now;
            }
        }

        self.ask_if_quiet(tx_wire).await?;
        self.check_gone_ahead();
        if self.active_suite.is_some() {
            for _ in 0..acts_a_tick() {
                if self.far_ahead() {
                    break;
                }
                self.acted_now = false;
                self.step_suite(tx_wire).await?;
                if !self.acted_now || self.active_suite.is_none() {
                    break;
                }
            }
        } else if self.mode == EngineMode::Worker {
            // (only with a job about: after a walk that ended in water it swam off before the server had looked where it was)
            if self.server_has_active_jobs && self.active_lease.is_none() && self.trip.is_none() {
                self.leave_water();
            }
            let mut to_bed = false;
            if self.active_lease.is_none()
                && self.pending_report.is_none()
                && self.pending_claim.is_none()
            {
                // no more work in the mine: what it carries goes to the chests
                if self.mine_haul
                    && self.trip.is_none()
                    && (self.idle_streak >= 2 || self.tick_num < self.rest_until)
                    && (!self.server_has_active_jobs
                        || (self.idle_streak >= 60 || self.tick_num < self.rest_until)
                            && self.inv.free_player_slots() < 20)
                {
                    self.mine_haul = false;
                    if self
                        .base
                        .as_ref()
                        .is_some_and(|b| self.trip_dump_due(&b.1, true))
                    {
                        self.start_trip("last dump".into());
                        // (nothing to take along: 16 bots carried 850 bread and torches off that nobody needed any more)
                        if let Some(t) = self.trip.as_mut() {
                            t.only = Some(TripPart::Dump);
                        }
                    }
                }
                if (self.completed_chunks > 0 || self.seen_active_job)
                    && !self.server_has_active_jobs
                    && self.idle_streak >= 4
                    && self.trip.is_none()
                {
                    crate::ledger::emit(
                        json!({"event":"worker_done","worker":self.name,"chunks":self.completed_chunks}),
                    );
                    crate::ledger::emit(
                        json!({"event":"probe_passed","worker":self.name,"fleet":true,"chunks":self.completed_chunks}),
                    );
                    self.done = true;
                    return Ok(());
                }
                // the respawn point first: a bot that dies respawns at the world's spawn, hundreds of blocks
                // from the job (a 2-bot trench run walked back through the same mobs after every death)
                // Air, food and mobs before the bed. (Not a return: that left out the moving at the end of the tick, and a
                // bot that died while it waited for a section stood where it came back for 80 s, under water or shot at.)
                let bed_next = self.positioned
                    && self.trip.is_none()
                    && self.spawn_bed.is_none_or(|b| !b.done);
                if bed_next && self.survive(tx_wire).await? {
                    to_bed = true;
                } else if bed_next && self.step_spawn_bed(tx_wire).await? {
                    self.act = Some("bed");
                    to_bed = true;
                }
                // a base trip comes before the next section (batchBaseTrips: everything in one go)
                if !to_bed && self.positioned && self.trip.is_none() && self.tick_num % 20 == 0 {
                    // (not out of the pit only to empty the pockets once there has been no section for a while: the
                    // pillar up stood in a section done long ago, 22 times in the S1 Airport's last nine minutes)
                    if let Some(reason) = self.trip_reason(false) {
                        let shut = self.shut_in();
                        if shut && self.tick_num < self.section_over + 40 {
                            // the job may be over with this section: the server says so within a second. (T43 dug the S1
                            // Airport's last section and went to empty its pockets: a pillar of 20 in the finished pit)
                            self.next_claim =
                                self.next_claim.max(now + Duration::from_millis(1100));
                        } else if !shut
                            || (self.server_has_active_jobs
                                && (self.idle_streak < 5 || reason != "dump"))
                        {
                            self.start_trip(reason);
                        }
                    }
                }
                if !to_bed
                    && now >= self.next_claim
                    && self.trip.is_none()
                    && (self.tick_num >= self.rest_until || !self.server_has_active_jobs)
                {
                    self.claim_serial += 1;
                    let cid = format!("{}-{}", self.name, self.claim_serial);
                    let msg = claim_work_msg(&cid, self.last_project_hash.as_deref());
                    tx_wire.send_fleet(&msg).await?;
                    self.pending_claim = Some(cid);
                    let delay = if self.seen_active_job && !self.server_has_active_jobs {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_secs(1)
                    };
                    self.next_claim = now + delay;
                }
            }

            if self.active_lease.is_some() {
                self.step_active_lease(tx_wire).await?;
            } else if self.active_suite.is_none() && self.positioned && !to_bed {
                // waiting for work: the last sections of the 64-bot trench left most bots idle at night and
                // zombies killed 24 of them, standing
                if !self.survive(tx_wire).await? {
                    if self.trip.is_some() {
                        self.step_trip(tx_wire).await?;
                    } else if !self.break_out(tx_wire).await?
                        && !self.step_off_island(tx_wire).await?
                    {
                        self.make_room();
                    }
                }
            }
        }

        // (a job's bridge done: sneaking on, a bot walked the 300 blocks to its section at a normal walk)
        if self.sneaking && self.active_suite.is_none() && self.tick_num > self.sneak_tick + 10 {
            self.set_sneak(tx_wire, false).await?;
        }
        // sprint along a path of 3 waypoints or more, on the ground, out of water, not sneaking or eating,
        // food over 6 (vanilla's rule); the flag is changed only on the ground, a jump keeps it
        if self.stepper.on_ground || self.stepper.in_water {
            let eating = self
                .active_suite
                .as_ref()
                .is_some_and(|s| s.eating_until_tick > 0);
            // (a bot that strides does not sprint: the server charges food for sprinted metres only)
            // Nor in a fight: stepping back and round a crowd is worked out for a walker (five husks were beaten 107
            // times of 128 with strides, 128 of 128 without)
            let fighting = self
                .fight
                .is_some_and(|f| self.entities.by_id.contains_key(&f.0));
            self.stepper.stride = if self.sneaking || eating || fighting {
                0.0
            } else {
                stride()
            };
            let want = self.stepper.waypoints.len() >= 3
                && (self.stepper.stride == 0.0 || self.stepper.careful > 0)
                && !self.stepper.in_water
                && !self.sneaking
                && !eating
                && self.food > 6
                && self.pending_break.is_none()
                && std::env::var_os("MANHATTAN_NO_SPRINT").is_none();
            if want != self.stepper.sprint {
                self.stepper.sprint = want;
                let action = if want { 1 } else { 2 };
                tx_wire
                    .send(
                        SB_PLAYER_COMMAND,
                        &encode_player_command(self.entity_id, action),
                    )
                    .await?;
            }
        }
        // (with nothing under the feet any more it falls all the same: bots held here over a block others had dug hung in
        // the air until the server kicked them for flying)
        let [px, py, pz] = self.pose.xyz;
        let stands = self.stepper.in_water
            || self.stepper.on_ground && movement::has_floor_support(&self.world, px, py, pz);
        if stride() > 0.0 && self.lead.blocks() > MAX_LEAD && stands && self.pending_break.is_none()
        {
            self.held_ticks += 1;
            self.hold_stall_clocks();
            if self.held_ticks % 20 == 0 {
                crate::ledger::emit(
                    json!({"event":"held","worker":self.name,"ticks":self.held_ticks,"lead":self.lead.blocks(),"marks":self.lead.marks.len(),
                    "oldest":self.lead.oldest().map(|t| self.tick_num - t),"heard":self.tick_num - self.heard_tick,"acked":self.acked_seq,"seq":self.block_seq,"pos":self.pose.xyz}),
                );
            }
            if self
                .lead
                .newest()
                .is_none_or(|t| self.tick_num > t + 100 && !self.server_quiet())
            {
                self.mark_position(tx_wire).await?;
            }
            // the position once a second all the same, like a client that stands still: the server looks only at a
            // position packet whether a player floats, and kicked bots whose last one was over air as it saw it
            self.send_movement(tx_wire, self.stepper.on_ground, false)
                .await?;
            tx_wire.send(SB_CLIENT_TICK_END, &[]).await?;
            return Ok(());
        }
        self.held_ticks = 0;
        if self.stepper.has_path() || self.pending_break.is_some() {
            self.busy_tick = self.tick_num;
        }
        let (on_ground, h_coll) = self.stepper.tick(&mut self.pose, &self.world);
        if on_ground || self.stepper.in_water {
            self.ground_y = self.pose.block_pos().1;
        }
        self.send_movement(tx_wire, on_ground, h_coll).await?;
        tx_wire.send(SB_CLIENT_TICK_END, &[]).await?;
        Ok(())
    }

    /// Like the vanilla client: position when it moved (or every 20 ticks), rotation when it turned, the
    /// flags alone when only they changed, otherwise nothing. Each position packet costs the server entity
    /// tracking work; one every tick from every bot starved a server with 64 of them.
    async fn send_movement(
        &mut self,
        tx_wire: &mut WireWriter,
        on_ground: bool,
        h_coll: bool,
    ) -> Result<()> {
        let moved = self.sent_pos.is_none_or(|p| {
            (p[0] - self.pose.xyz[0]).powi(2)
                + (p[1] - self.pose.xyz[1]).powi(2)
                + (p[2] - self.pose.xyz[2]).powi(2)
                > 2.0e-4 * 2.0e-4
        }) || self.pos_reminder >= 19;
        let rotated = self.sent_rot != Some(self.pose.angles);
        let flags_changed = self.sent_flags != Some((on_ground, h_coll));
        if moved && rotated {
            tx_wire
                .send(
                    SB_MOVE_PLAYER_POS_ROT,
                    &encode_move_pos_rot(&self.pose, on_ground, h_coll),
                )
                .await?;
        } else if moved {
            tx_wire
                .send(
                    SB_MOVE_PLAYER_POS,
                    &encode_move_pos(&self.pose, on_ground, h_coll),
                )
                .await?;
        } else if rotated {
            tx_wire
                .send(
                    SB_MOVE_PLAYER_ROT,
                    &encode_move_rot(&self.pose, on_ground, h_coll),
                )
                .await?;
        } else if flags_changed {
            tx_wire
                .send(
                    SB_MOVE_PLAYER_STATUS_ONLY,
                    &encode_move_status(on_ground, h_coll),
                )
                .await?;
        }
        if moved {
            self.moves
                .push_back((self.tick_num, self.pose.xyz, on_ground));
            self.log_fall(on_ground);
            if self.moves.len() > 6 {
                self.moves.pop_front();
            }
            let step = self.sent_pos.map_or(0.0, |p| {
                ((p[0] - self.pose.xyz[0]).powi(2)
                    + (p[1] - self.pose.xyz[1]).powi(2)
                    + (p[2] - self.pose.xyz[2]).powi(2))
                .sqrt()
            });
            self.lead.gone += step;
            if step > 0.05 && stride() > 0.0 && self.pending_break.is_none() {
                self.mark_position(tx_wire).await?;
            }
            self.sent_pos = Some(self.pose.xyz);
            self.pos_reminder = 0;
        } else {
            self.pos_reminder += 1;
        }
        if rotated {
            self.sent_rot = Some(self.pose.angles);
        }
        self.sent_flags = Some((on_ground, h_coll));
        Ok(())
    }

    /// Asks the server to say when it has handled the moves so far: the abort of a dig far out of reach, which it
    /// answers and otherwise ignores (it would end a dig under way: never during one).
    async fn mark_position(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        self.block_seq += 1;
        self.lead.marked(self.block_seq, self.tick_num);
        let f = self.pose.block_pos();
        let mark = encode_player_action(
            PlayerActionKind::AbortDestroyBlock,
            f.0,
            f.1 + 64,
            f.2,
            Direction::Down,
            self.block_seq,
        );
        tx_wire.send(SB_PLAYER_ACTION, &mark).await
    }

    /// The server stands still: no packet of any kind for 2 s, not even the answer to ask_if_quiet's question.
    fn server_quiet(&self) -> bool {
        self.tick_num > self.heard_tick + 40
    }

    /// In a quiet world a healthy server may send nothing for seconds: after 1 s of silence ask for an answer (the
    /// abort of a dig that is not going on; never while digging, it would end that).
    async fn ask_if_quiet(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let silent = self.tick_num.saturating_sub(self.heard_tick);
        if silent < 20 || silent % 20 != 0 || self.pending_break.is_some() || !self.positioned {
            return Ok(());
        }
        self.block_seq += 1;
        let f = self.pose.block_pos();
        let ask = encode_player_action(
            PlayerActionKind::AbortDestroyBlock,
            f.0,
            f.1,
            f.2,
            Direction::Down,
            self.block_seq,
        );
        tx_wire.send(SB_PLAYER_ACTION, &ask).await
    }
}

/// The blocks to clear without the ones the bot placed itself, or all of them when there are no others.
fn without_own(
    cands: Vec<(i32, i32, i32, i32)>,
    own: &HashSet<(i32, i32, i32)>,
) -> Vec<(i32, i32, i32, i32)> {
    let others: Vec<_> = cands
        .iter()
        .copied()
        .filter(|c| !own.contains(&(c.0, c.1, c.2)))
        .collect();
    if others.is_empty() { cands } else { others }
}

/// Whether a walk to the chests `far` blocks off and back pays for `saved` ticks of digging: at walking speed, with
/// 15 s at the chests, and half as much again for a way that is not straight.
fn trip_pays(saved: u64, far: f64) -> bool {
    saved as f64 > (far * 2.0 / 4.3 * 20.0 + 300.0) * 1.5
}

/// Where a pillar in this cell leads out: the cell beside its top to step off to, 2 to 16 up, with the way there open.
fn shaft_exit(world: &World, foot: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
    let open = |x: i32, y: i32, z: i32| world.is_passable(x, y, z) && !world.is_fluid(x, y, z);
    if !world.is_solid(foot.0, foot.1 - 1, foot.2) || !open(foot.0, foot.1, foot.2) {
        return None;
    }
    (1..=16)
        .take_while(|k| open(foot.0, foot.1 + k + 1, foot.2))
        .filter(|k| *k >= 2)
        .find_map(|k| {
            [(1, 0), (0, 1), (-1, 0), (0, -1)]
                .map(|(dx, dz)| (foot.0 + dx, foot.1 + k, foot.2 + dz))
                .into_iter()
                .find(|c| {
                    world.is_solid(c.0, c.1 - 1, c.2)
                        && open(c.0, c.1, c.2)
                        && open(c.0, c.1 + 1, c.2)
                })
        })
}

/// The bed to try next: the one it is on its way to, else the nearest not tried yet (`beds` is sorted by distance).
fn next_bed(beds: &[[i32; 3]], tried: &[[i32; 3]], on_the_way: Option<[i32; 3]>) -> [i32; 3] {
    let free = |b: &[i32; 3]| !tried.contains(b);
    on_the_way
        .filter(|b| beds.contains(b) && free(b))
        .or_else(|| beds.iter().copied().find(free))
        .unwrap_or(beds[0])
}

/// The server takes 10 blocks between two of its ticks, however long those are, then it puts the bot back.
const MAX_LEAD: f64 = 8.2;

/// How far the bot is ahead of what the server has handled. In each tick the server first answers the last block
/// action and then measures from where the bot is, so the answer to a mark sent after a move starts a new 10 blocks.
#[derive(Debug, Default)]
struct Lead {
    /// blocks moved in all
    gone: f64,
    /// of those, the ones the server has answered for
    handled: f64,
    /// marks not answered yet: sequence, blocks moved by then, tick
    marks: VecDeque<(i32, f64, u64)>,
}

impl Lead {
    fn blocks(&self) -> f64 {
        self.gone - self.handled
    }

    fn oldest(&self) -> Option<u64> {
        self.marks.front().map(|m| m.2)
    }

    fn newest(&self) -> Option<u64> {
        self.marks.back().map(|m| m.2)
    }

    /// (one the server lost is made up for by the answer to the next. Old ones were dropped here: with a server 5 s
    /// behind each answer came for a mark already gone, and bots were held for 18 s under water)
    fn marked(&mut self, seq: i32, tick: u64) {
        if self.marks.len() >= 256 {
            self.marks.remove(128);
        }
        self.marks.push_back((seq, self.gone, tick));
    }

    fn answered(&mut self, seq: i32) {
        while let Some(m) = self.marks.front().filter(|m| m.0 <= seq) {
            self.handled = m.1;
            self.marks.pop_front();
        }
    }
}

/// The job's base for restock and dump trips: chests and areas by use, and the survival settings.
#[derive(Debug, Default, Clone)]
struct BasePlan {
    /// tool chests and supply areas (tools and food)
    tools: (Vec<[i32; 3]>, Vec<Box3>),
    /// scaffold chests and areas (keep blocks; the tool sources too)
    scaffold: (Vec<[i32; 3]>, Vec<Box3>),
    /// dump chests and areas
    dump: (Vec<[i32; 3]>, Vec<Box3>),
    want: Vec<(String, u32)>,
    keep: Vec<(String, u32)>,
    restock: bool,
    dump_on: bool,
    dump_free_below: u32,
    /// walk over the drops of a dug section
    pickup: bool,
    /// the project's beds (bed and bed pool): a bot sets its respawn point at one
    beds: Vec<[i32; 3]>,
    sleep: bool,
}

/// Progress of setting the respawn point at a base bed.
#[derive(Debug, Clone, Copy)]
struct SpawnBed {
    clicks: u8,
    last_click: u64,
    since: u64,
    done: bool,
}

impl BasePlan {
    fn from_project(p: &Project) -> Self {
        let pl = &p.places;
        let sv = &p.survival;
        let boxes = |v: &Vec<[i32; 6]>| v.iter().map(|b| Box3::from_bounds(*b)).collect::<Vec<_>>();
        let mut dump_chests: Vec<[i32; 3]> = pl.dump_chest.into_iter().collect();
        dump_chests.extend(pl.extra_dump_chests.iter().copied());
        let mut tool_chests: Vec<[i32; 3]> = pl
            .tool_chest
            .into_iter()
            .chain(pl.extra_tool_chests.iter().copied())
            .collect();
        tool_chests.extend(pl.material_chests.iter().copied());
        let mut tool_boxes = boxes(&pl.supply_areas);
        tool_boxes.extend(boxes(&pl.material_areas));
        let mut want: Vec<(String, u32)> = sv.want.iter().map(|(k, v)| (k.clone(), *v)).collect();
        if want.is_empty() {
            // no list in the project: one tool of each kind and some food
            want = [
                ("diamond_pickaxe", 1),
                ("diamond_shovel", 1),
                ("diamond_axe", 1),
                ("diamond_sword", 1),
                ("food", 16),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        }
        want.sort();
        let mut keep: Vec<(String, u32)> = sv.keep.iter().map(|(k, v)| (k.clone(), *v)).collect();
        keep.sort();
        Self {
            tools: (tool_chests, tool_boxes),
            scaffold: (
                pl.scaffold_chest
                    .into_iter()
                    .chain(pl.extra_scaffold_chests.iter().copied())
                    .collect(),
                boxes(&pl.scaffold_areas),
            ),
            dump: (dump_chests, boxes(&pl.dump_areas)),
            want,
            keep,
            restock: sv.restock_enabled,
            dump_on: sv.dump_enabled,
            dump_free_below: sv.dump_free_slots_below,
            pickup: sv.pickup_enabled && sv.pickup_drops,
            sleep: sv.sleep_enabled,
            beds: pl
                .bed
                .into_iter()
                .chain(pl.extra_beds.iter().copied())
                .chain(pl.bed_pool.iter().copied())
                .collect(),
        }
    }

    fn has_tools(&self) -> bool {
        !(self.tools.0.is_empty() && self.tools.1.is_empty())
    }

    fn has_scaffold(&self) -> bool {
        !(self.scaffold.0.is_empty() && self.scaffold.1.is_empty())
    }
}

/// The part of a base trip a DUMP or RESTOCK task asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TripPart {
    Dump,
    Restock,
}

#[derive(Debug, Default)]
struct Trip {
    /// Only this part, whatever the project's survival settings say.
    only: Option<TripPart>,
    /// 0 dump, 1 tools and food, 2 keep blocks, 3 done
    stage: u8,
    chests: Option<Vec<[i32; 3]>>,
    idx: usize,
    chest_since: u64,
    /// The nearest it has been to that chest.
    chest_near: f64,
    started: u64,
    /// Ticks it may take.
    limit: u64,
    click_cd: u64,
    same_slot: (i16, u32),
    /// items the bot carried when it last clicked: the next click waits for the inventory to change (or
    /// 10 ticks), else it saw the old inventory and took 5 pickaxes for 2
    carried_at_click: Option<(u32, u64)>,
    took: Vec<String>,
    dumped: u32,
    reason: String,
}

/// `p` lies within `r` of the segment from `a` to `b`, between its ends.
fn near_segment(a: [f64; 3], b: [f64; 3], p: [f64; 3], r: f64) -> bool {
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ap = [p[0] - a[0], p[1] - a[1], p[2] - a[2]];
    let len2 = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    if len2 < 1e-9 {
        return false;
    }
    let t = (ap[0] * ab[0] + ap[1] * ab[1] + ap[2] * ab[2]) / len2;
    // (one right beside the shooter is not in the way: two bots side by side held their shots for each other for a minute)
    if !(0.0..=1.0).contains(&t) || t * len2.sqrt() < 0.8 {
        return false;
    }
    let c = [
        a[0] + ab[0] * t - p[0],
        a[1] + ab[1] * t - p[1],
        a[2] + ab[2] * t - p[2],
    ];
    c[0] * c[0] + c[1] * c[1] + c[2] * c[2] <= r * r
}

/// No solid block on the straight line from `a` to `b` (the cells of the two ends aside): an arrow can fly it.
fn clear_shot(world: &World, a: [f64; 3], b: [f64; 3]) -> bool {
    let cell = |p: [f64; 3]| {
        (
            p[0].floor() as i32,
            p[1].floor() as i32,
            p[2].floor() as i32,
        )
    };
    let (ca, cb) = (cell(a), cell(b));
    let d = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2) + (b[2] - a[2]).powi(2)).sqrt();
    let n = (d / 0.2).ceil().max(1.0) as i32;
    (1..n).all(|i| {
        let t = f64::from(i) / f64::from(n);
        let c = cell([
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]);
        c == ca || c == cb || !world.is_solid(c.0, c.1, c.2)
    })
}

/// The pitch (degrees, negative is up) that drops a full-draw arrow `dy` above the launch point after
/// `horiz` blocks: speed 3, each tick it moves, slows by 0.99 and falls 0.05. The flat arc; None out of range.
fn bow_pitch(horiz: f64, dy: f64) -> Option<f32> {
    let height_at = |pitch: f64| -> Option<f64> {
        let p = pitch.to_radians();
        let (mut h, mut y) = (0.0, 0.0);
        let (mut vh, mut vy) = (3.0 * p.cos(), -3.0 * p.sin());
        for _ in 0..300 {
            if h + vh >= horiz {
                return Some(y + vy * (horiz - h) / vh);
            }
            h += vh;
            y += vy;
            vh *= 0.99;
            vy = vy * 0.99 - 0.05;
            if vh < 1e-3 {
                break;
            }
        }
        None
    };
    // from aiming down to aiming up, the first pitch whose arc passes at or over the target: the flat arc
    let reaches = |pitch: f64| height_at(pitch).is_some_and(|h| h >= dy);
    let mut down = 80.0f64;
    if reaches(down) {
        return Some(80.0);
    }
    let mut up = down;
    loop {
        up -= 1.0;
        if up < -89.0 {
            return None;
        }
        if reaches(up) {
            break;
        }
        down = up;
    }
    for _ in 0..30 {
        let mid = (up + down) / 2.0;
        if height_at(mid).is_some_and(|h| h >= dy) {
            up = mid;
        } else {
            down = mid;
        }
    }
    Some(up as f32)
}

/// Where this Engine's bots stand, by name: bots do not push each other apart, and 25 in one cell die of
/// cramming (64-bot trench: 7 died at once on the path from spawn).
static BOT_POSITIONS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, [f64; 3]>>> =
    std::sync::OnceLock::new();

/// Cells a bot of this Engine wants to build in while another one stands there, and until when: an idle bot moves off.
static WANTED_CELLS: std::sync::OnceLock<std::sync::Mutex<HashMap<(i32, i32, i32), Instant>>> =
    std::sync::OnceLock::new();

fn wanted_cells() -> &'static std::sync::Mutex<HashMap<(i32, i32, i32), Instant>> {
    WANTED_CELLS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// The health at which `would_fall` allows only a fall that does not hurt.
const NO_HARM: f32 = 6.0;

fn bot_health() -> &'static std::sync::Mutex<HashMap<String, f32>> {
    static HEALTH: std::sync::OnceLock<std::sync::Mutex<HashMap<String, f32>>> =
        std::sync::OnceLock::new();
    HEALTH.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn bot_positions() -> &'static std::sync::Mutex<HashMap<String, [f64; 3]>> {
    BOT_POSITIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Whether this Engine has enough bots to crush one another at a chest.
fn many_bots() -> bool {
    bot_positions().lock().is_ok_and(|m| m.len() > 16)
}

/// How far outside its boxes a job plugs the sources that run into it.
const UPSTREAM: i32 = 8;

/// The longest a bite is waited for: 32 server ticks, which a loaded server stretches (it ends as soon as the food
/// level rises).
const LEASE_EAT_TICKS: u64 = 240;

/// MANHATTAN_SHIELD=0: bots fight without (to compare).
fn use_shield() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("MANHATTAN_SHIELD").map_or(true, |v| v != "0"))
}

/// How long a dig or placement waits for the server's acknowledgement. It always comes, late when the server
/// stalls; a minute without it means the action got lost.
const ACTION_ACK_TICKS: u64 = 1200;

/// Digs a bot may have under way without the server's answer (a tick's work and the way there and back).
fn digs_ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| {
        std::env::var("MANHATTAN_AHEAD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64)
            .max(1)
    })
}

/// Blocks a bot may dig or place in one tick.
fn acts_a_tick() -> usize {
    static ACTS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    if !fast() {
        return 1;
    }
    *ACTS.get_or_init(|| {
        std::env::var("MANHATTAN_ACTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(48)
            .clamp(1, 64)
    })
}

static FAST: std::sync::LazyLock<std::sync::atomic::AtomicBool> =
    std::sync::LazyLock::new(|| fast_from_env().unwrap_or(true).into());

/// What the environment variable MANHATTAN_FAST asks for, if it is set: 0 is off.
pub fn fast_from_env() -> Option<bool> {
    std::env::var("MANHATTAN_FAST").ok().map(|v| v != "0")
}

type JobAreas = HashMap<String, Vec<Vec<Box3>>>;

/// The areas of every project a bot of this process has been given, by the project's hash.
fn job_areas() -> &'static std::sync::Mutex<JobAreas> {
    static AREAS: std::sync::OnceLock<std::sync::Mutex<JobAreas>> = std::sync::OnceLock::new();
    AREAS.get_or_init(Default::default)
}

fn note_areas(hash: &str, project: &Project) {
    let areas = project
        .places
        .areas
        .values()
        .map(|a| a.iter().map(|b| Box3::from_bounds(*b)).collect())
        .collect();
    if let Ok(mut m) = job_areas().lock() {
        m.insert(hash.to_owned(), areas);
    }
}

/// The boxes of all areas but the one these boxes are part of.
fn other_areas(own: &[Box3]) -> Vec<Box3> {
    let meets = |a: &Box3| {
        own.iter().any(|b| {
            a.x <= b.east
                && b.x <= a.east
                && a.y <= b.top
                && b.y <= a.top
                && a.z <= b.south
                && b.z <= a.south
        })
    };
    job_areas().lock().map_or_else(
        |_| Vec::new(),
        |m| {
            m.values()
                .flatten()
                .filter(|a| !a.iter().any(meets))
                .flatten()
                .copied()
                .collect()
        },
    )
}

/// A bot has begun to dig: the tests count from here, a slow server start does not shift what they do.
pub static DUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns fast mode on or off for every bot of this process, the running ones from their next tick.
pub fn set_fast(on: bool) {
    FAST.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the bots may do what the server accepts beyond the normal client. On unless MANHATTAN_FAST=0 or
/// [`set_fast`] turned it off.
fn fast() -> bool {
    FAST.load(std::sync::atomic::Ordering::Relaxed)
}

/// Blocks a bot moves in a tick along its path; 0 walks and sprints like the normal client.
fn stride() -> f64 {
    static STRIDE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    if !fast() {
        return 0.0;
    }
    *STRIDE.get_or_init(|| {
        std::env::var("MANHATTAN_STRIDE")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(4.0)
            .clamp(0.0, 8.0)
    })
}

/// How far from the eye to the block's nearest point a dig may start, or a block be placed against: the client's 4.5, or just inside the server's 5.5.
fn dig_reach() -> f64 {
    if fast() { 5.3 } else { 4.5 }
}

/// Ticks after the start at which the server takes the stop: it wants (ticks passed + 1) * progress of 0.7 or more.
fn hurried_ticks(progress: f32) -> u64 {
    if progress <= 0.0 {
        return u64::MAX;
    }
    ((0.7 / progress - 1.0e-4).ceil() as u64).saturating_sub(1)
}

/// A block placement the server has not acknowledged yet.
struct PendingPlace {
    seq: i32,
    target: (i32, i32, i32),
    hotbar: u8,
    item: (crate::inventory::SlotItem, u32),
    sent_tick: u64,
    /// What was in the cell, while the world here shows the block and the server has not said what is there.
    ahead_of: Option<u32>,
}

struct WireWriter {
    compression: Option<usize>,
    enc: Option<crate::crypto::Aes128Cfb8>,
    tx: tokio::net::tcp::OwnedWriteHalf,
}

impl WireWriter {
    async fn send(&mut self, id: usize, data: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        crate::prof::packet_out(id as usize, data.len());
        let frame = encode_packet(id, data, self.compression, self.enc.as_mut())?;
        self.tx.write_all(&frame).await?;
        Ok(())
    }

    async fn send_fleet(&mut self, envelope: &Value) -> Result<()> {
        let raw = envelope.to_string();
        for frame in crate::fleet::frame_for_wire(&raw)? {
            self.send(
                SB_CUSTOM_PAYLOAD,
                &[string(CHANNEL), string(&frame)].concat(),
            )
            .await?;
        }
        Ok(())
    }
}

/// The blocks each bot placed when its connection broke off, by server and bot (the same bot can join another server).
fn left_standing() -> &'static std::sync::Mutex<HashMap<String, HashSet<(i32, i32, i32)>>> {
    static LEFT: std::sync::OnceLock<std::sync::Mutex<HashMap<String, HashSet<(i32, i32, i32)>>>> =
        std::sync::OnceLock::new();
    LEFT.get_or_init(Default::default)
}

/// A bot that lost its connection still knows its own pillar when it is back: the server stood still for 14 s, kicked one in
/// its jump for flying, and the pillar's foot stayed beside the job.
impl Drop for WorkerState {
    fn drop(&mut self) {
        // (in a schematic build whoever holds the section next takes them down, this bot too if it gets it back: back without
        // a section, it kept eight of them to itself until the end)
        if !self.done && self.schem_key().is_some() {
            self.hand_on_own_blocks();
        }
        if !self.done && !self.world.own_placed.is_empty() {
            if let Ok(mut left) = left_standing().lock() {
                left.insert(
                    self.home.clone(),
                    std::mem::take(&mut self.world.own_placed),
                );
            }
        }
    }
}

/// The fillers and pillars of a schematic build whose bot lost its section or gave it back, by job: the next one there
/// takes them down. (Two bots fell, others built on, and 85 blocks of their pillars stayed.)
/// (With the time each was handed on.)
type HandedOn = HashMap<String, HashMap<(i32, i32, i32), i64>>;

fn handed_on() -> &'static std::sync::Mutex<HandedOn> {
    static LEFT: std::sync::OnceLock<std::sync::Mutex<HandedOn>> = std::sync::OnceLock::new();
    LEFT.get_or_init(Default::default)
}

/// Cells of a schematic build that a bot dug open and could not close itself, by job: since when, and how many gave up on
/// them. The next bot that is done with its section closes them.
type LeftOpen = HashMap<String, HashMap<(i32, i32, i32), (i64, u32)>>;

fn opened() -> &'static std::sync::Mutex<LeftOpen> {
    static OPEN: std::sync::OnceLock<std::sync::Mutex<LeftOpen>> = std::sync::OnceLock::new();
    OPEN.get_or_init(Default::default)
}

/// The fillers of each bot at work on a schematic build, by job and bot.
type Standing = HashMap<String, HashMap<String, HashSet<(i32, i32, i32)>>>;

fn standing() -> &'static std::sync::Mutex<Standing> {
    static STAND: std::sync::OnceLock<std::sync::Mutex<Standing>> = std::sync::OnceLock::new();
    STAND.get_or_init(Default::default)
}

/// What is known of a schematic job's sections.
#[derive(Default)]
struct Sections {
    /// What stood in each before the build and is no part of it, by the section's first box corner.
    stood: HashMap<(i32, i32, i32), HashSet<(i32, i32, i32)>>,
    surveyed: Vec<Box3>,
    done: Vec<Box3>,
    /// Fillers bots have put up and nobody has dug again: in a stone farm nothing else tells them from the farm's own stone.
    fillers: HashSet<(i32, i32, i32)>,
    /// The chunk columns somebody has looked over after they were done.
    looked: HashSet<(i32, i32)>,
}

fn sections() -> &'static std::sync::Mutex<HashMap<String, Sections>> {
    static SECTIONS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Sections>>> =
        std::sync::OnceLock::new();
    SECTIONS.get_or_init(Default::default)
}

impl WorkerState {
    /// Notes a filler of the schematic job as put up, or as gone.
    fn note_filler(&self, c: (i32, i32, i32), up: bool) {
        let Some(key) = self.schem_key() else { return };
        if let Ok(mut all) = sections().lock() {
            let s = all.entry(key).or_default();
            if up {
                s.fillers.insert(c);
            } else {
                s.fillers.remove(&c);
            }
        }
    }

    /// No other bot of this Engine is at work on the job: what is left now nobody else puts right.
    fn alone(&self) -> bool {
        let Some(key) = self.schem_key() else {
            return false;
        };
        standing().lock().is_ok_and(|all| {
            all.get(&key)
                .is_none_or(|bots| bots.keys().all(|n| *n == self.name))
        })
    }

    fn schem_key(&self) -> Option<String> {
        self.active_lease
            .as_ref()
            .filter(|l| l.kind == "SCHEM_BUILD")
            .map(|l| format!("{} {} {}", server_here(), l.project_hash, l.job_id))
    }

    /// See opened.
    fn leave_open(&mut self, these: Vec<(i32, i32, i32)>) {
        let Some(key) = self.schem_key().filter(|_| !these.is_empty()) else {
            return;
        };
        if let Ok(mut open) = opened().lock() {
            let (now, all) = (now_ms(), open.entry(key).or_default());
            for c in these {
                let e = all.entry(c).or_insert((now, 0));
                *e = (now, e.1 + 1);
            }
        }
    }

    /// Fillers it has dug that were still on its list: another bot put its own in the same cells, this one took them for the
    /// old ones, and the other fell 22. (Two looks, two seconds apart: the server may put a block back.)
    fn forget_dug_blocks(&mut self) {
        let world = &self.world;
        let gone: HashSet<_> = world
            .own_placed
            .iter()
            .copied()
            .filter(|c| {
                world.chunks.contains_key(&(c.0 >> 4, c.2 >> 4)) && !world.is_solid(c.0, c.1, c.2)
            })
            .filter(|c| !self.pending_places.iter().any(|p| p.target == *c))
            .collect();
        for c in gone.intersection(&self.dug_own) {
            self.world.own_placed.remove(c);
            self.note_filler(*c, false);
            if self.trace_clicks {
                crate::ledger::emit(json!({"event":"own_dug","worker":self.name,"target":c}));
            }
        }
        self.dug_own = gone;
    }

    /// See standing.
    fn tell_own_blocks(&mut self) {
        let Some(key) = self.schem_key() else { return };
        if let Ok(mut all) = standing().lock() {
            all.entry(key)
                .or_default()
                .insert(self.name.clone(), self.world.own_placed.clone());
        }
    }

    /// One of these cells holds another bot's filler.
    fn fillers_of_others(&self, these: &[(i32, i32, i32)]) -> bool {
        let Some(key) = self.schem_key() else {
            return false;
        };
        let theirs = standing().lock().is_ok_and(|all| {
            all.get(&key).is_some_and(|bots| {
                bots.iter()
                    .any(|(n, own)| *n != self.name && these.iter().any(|c| own.contains(c)))
            })
        });
        theirs
            || handed_on().lock().is_ok_and(|all| {
                all.get(&key)
                    .is_some_and(|left| these.iter().any(|c| left.contains_key(c)))
            })
    }

    /// See jobs::pushed.
    fn follow_pushed_blocks(&mut self) {
        let Some(plan) = self
            .world
            .built
            .clone()
            .filter(|_| self.schem_key().is_some())
        else {
            return;
        };
        for (from, to) in jobs::pushed(&self.world, &plan, &self.world.own_placed) {
            crate::ledger::emit(
                json!({"event":"filler_pushed","worker":self.name,"from":from,"to":to}),
            );
            self.world.own_placed.remove(&from);
            self.world.own_placed.insert(to);
        }
    }

    /// Blocks that pistons moved two seconds ago and that did not come back, in sections that may be done: whoever is next
    /// done with its own puts them right. (A filler between two rows of pistons: they pushed four finished blocks on by one.)
    fn hand_on_moved_blocks(&mut self) {
        // (called every two seconds: at the second look)
        let over: Vec<_> = self
            .world
            .moved
            .iter()
            .filter(|(_, looks)| **looks > 0)
            .map(|(c, _)| *c)
            .collect();
        self.world.moved.values_mut().for_each(|looks| *looks += 1);
        let Some(key) = self.schem_key().filter(|_| !over.is_empty()) else {
            return;
        };
        let Some(plan) = self.world.built.clone() else {
            return;
        };
        let (mut wrong, mut holes) = (Vec::new(), Vec::new());
        for c in over {
            self.world.moved.remove(&c);
            let Some(want) = plan.cells.get(&c) else {
                continue;
            };
            let ours = self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.boxes.iter().any(|b| b.covers(c.0, c.1, c.2)));
            // (nor what this bot opened itself, or put there)
            let own = self.world.own_placed.contains(&c)
                || self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.job.has_cell(c));
            if ours
                || own
                || jobs::on_sticky_arm(&self.world, c)
                || self.fillers_of_others(&[c])
                || self.as_wanted(c)
                || self
                    .world
                    .block_name(c.0, c.1, c.2)
                    .is_some_and(|n| matches!(n, "moving_piston" | "piston_head"))
            {
                continue;
            }
            // (a note block with another's note stays, and is tuned)
            if self.world.is_solid(c.0, c.1, c.2) && !self.as_planned(c) {
                wrong.push(c);
            }
            if !crate::registry::block_info(*want).is_air() {
                holes.push(c);
            }
        }
        if wrong.is_empty() && holes.is_empty() {
            return;
        }
        crate::ledger::emit(
            json!({"event":"moved_blocks","worker":self.name,"wrong":wrong,"holes":holes}),
        );
        if let Ok(mut left) = handed_on().lock() {
            let now = now_ms();
            left.entry(key.clone())
                .or_default()
                .extend(wrong.into_iter().map(|c| (c, now)));
        }
        if let Ok(mut open) = opened().lock() {
            let (now, all) = (now_ms(), open.entry(key).or_default());
            for c in holes {
                // (every bot in sight tells: that is no failed try)
                all.entry(c).or_insert((now, 0));
            }
        }
    }

    /// Every fall of more than three blocks in schematic work, with the two or three seconds before it.
    fn log_fall(&mut self, on_ground: bool) {
        self.fall_log
            .push_back((self.tick_num, self.pose.xyz, on_ground));
        if self.fall_log.len() > 60 {
            self.fall_log.pop_front();
        }
        if !on_ground && !self.stepper.in_water {
            return;
        }
        let from = std::mem::replace(&mut self.stood, self.pose.xyz);
        let deep = from[1] - self.pose.xyz[1];
        if !(3.5..100.0).contains(&deep)
            || (from[0] - self.pose.xyz[0]).hypot(from[2] - self.pose.xyz[2]) > 8.0
        {
            return;
        }
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "SCHEM_BUILD")
        else {
            return;
        };
        let j = &l.job;
        crate::ledger::emit(
            json!({"event":"fell","worker":self.name,"from":from,"to":self.pose.xyz,"water":self.stepper.in_water,
            "doing":j.doing(),"way":j.way(),"steps":j.next_steps(),"next":self.stepper.waypoints.iter().take(4).collect::<Vec<_>>(),
            "path_target":self.path_target,"trip":self.trip.is_some(),"log":self.fall_log.iter().map(|m| (m.0, m.1.map(|v| (v * 100.0).round() / 100.0), m.2)).collect::<Vec<_>>()}),
        );
    }

    /// A block of the build a piston pushed out of `from`: whoever is near takes it down.
    fn hand_on_block(&mut self, from: (i32, i32, i32), to: (i32, i32, i32)) {
        let Some(key) = self.schem_key() else { return };
        crate::ledger::emit(json!({"event":"block_pushed","worker":self.name,"from":from,"to":to}));
        if let Ok(mut left) = handed_on().lock() {
            left.entry(key).or_default().insert(to, now_ms());
        }
    }

    /// See handed_on: this bot leaves the section it holds.
    fn hand_on_own_blocks(&mut self) {
        let left = self.left_open();
        self.leave_open(left);
        if let Some(key) = self.schem_key() {
            if let Ok(mut all) = standing().lock() {
                all.entry(key).or_default().remove(&self.name);
            }
        }
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "SCHEM_BUILD")
        else {
            return;
        };
        if self.world.own_placed.is_empty() {
            return;
        }
        if let Ok(mut left) = handed_on().lock() {
            let now = now_ms();
            left.entry(format!("{} {} {}", server_here(), l.project_hash, l.job_id))
                .or_default()
                .extend(self.world.own_placed.drain().map(|c| (c, now)));
        }
    }

    /// What it placed on its way to its section and left behind is the others' to take down: a pillar over a half-built
    /// track stood in another section's cells, and the bot there took it for somebody else's.
    fn hand_on_far_blocks(&mut self) {
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "SCHEM_BUILD")
        else {
            return;
        };
        let me = self.pose.block_pos();
        let far = |c: &(i32, i32, i32)| {
            // (nor what it is on its way to take down: handed on again two seconds later, nobody ever got there)
            !l.job.fetched.contains(c)
                && (c.0 - me.0).abs().max((c.2 - me.2).abs()) > 12
                && !l.boxes.iter().any(|b| {
                    c.0 >= b.x - 8 && c.0 <= b.east + 8 && c.2 >= b.z - 8 && c.2 <= b.south + 8
                })
        };
        let gone: Vec<_> = self
            .world
            .own_placed
            .iter()
            .filter(|c| far(c))
            .copied()
            .collect();
        if gone.is_empty() {
            return;
        }
        let key = format!("{} {} {}", server_here(), l.project_hash, l.job_id);
        for c in &gone {
            self.world.own_placed.remove(c);
        }
        if let Ok(mut left) = handed_on().lock() {
            let now = now_ms();
            left.entry(key)
                .or_default()
                .extend(gone.into_iter().map(|c| (c, now)));
        }
    }

    /// The section is done: what nobody took down or closed in 20 s, nearest first, up to 80 blocks off, and after 40 s up
    /// to 400. (Steps put up at the start stayed there: every section near them was done long before the last.) True: there
    /// is some.
    fn take_on_old_blocks(&mut self) -> bool {
        let Some(l) = self.active_lease.as_ref() else {
            return false;
        };
        let me = self.pose.block_pos();
        let (key, now) = (
            format!("{} {} {}", server_here(), l.project_hash, l.job_id),
            now_ms(),
        );
        let d = |c: &(i32, i32, i32)| (c.0 - me.0).abs().max((c.2 - me.2).abs());
        // (given up by four, nobody gets there)
        // (the last bot had put a pillar up two seconds before, handed it on, and was done)
        let alone = self.alone();
        let retook = &l.job.retook;
        let holes: Vec<_> = opened()
            .lock()
            .ok()
            .and_then(|mut open| {
                let all = open.get_mut(&key)?;
                // (as far as fillers: those a bot left at the far end of a 160 long farm stayed)
                let mut mine: Vec<_> = all
                    .iter()
                    .filter(|(c, (t, n))| {
                        *n <= 4
                            && (now > *t + 20_000 || alone && !retook.contains(c))
                            && d(c) <= 400
                    })
                    .map(|(c, _)| *c)
                    .collect();
                mine.sort_unstable_by_key(|c| (d(c), *c));
                mine.truncate(16);
                // (whoever takes it on has a minute; the count of those who gave up stays)
                for c in &mine {
                    if self.as_wanted(*c) {
                        all.remove(c);
                    } else if let Some(e) = all.get_mut(c) {
                        e.0 = now + 60_000;
                    }
                }
                Some(mine.into_iter().filter(|c| !self.as_wanted(*c)).collect())
            })
            .unwrap_or_default();
        if !holes.is_empty() {
            if let Some(l) = self.active_lease.as_mut() {
                l.job.retook.extend(holes.iter().copied());
            }
            if let Some(all) = handed_on()
                .lock()
                .ok()
                .as_mut()
                .and_then(|left| left.get_mut(&key))
            {
                for c in &holes {
                    if all.remove(c).is_some() {
                        self.world.own_placed.insert(*c);
                    }
                }
            }
            self.close_again(holes);
            return true;
        }
        let Ok(mut left) = handed_on().lock() else {
            return false;
        };
        let Some(all) = left.get_mut(&key) else {
            return false;
        };
        let mut old: Vec<_> = all
            .iter()
            .filter(|(c, t)| {
                if alone {
                    d(c) <= 400
                } else {
                    now > **t + 20_000 && d(c) <= if now > **t + 40_000 { 400 } else { 80 }
                }
            })
            .map(|(c, _)| *c)
            .collect();
        old.sort_unstable_by_key(|c| (d(c), *c));
        old.truncate(16);
        for c in &old {
            all.remove(c);
            self.world.own_placed.insert(*c);
        }
        drop(left);
        if let Some(l) = self.active_lease.as_mut() {
            l.job.fetched.extend(old.iter().copied());
        }
        !old.is_empty()
    }

    /// See handed_on: what stands within 8 blocks of the section it holds.
    fn take_on_own_blocks(&mut self) -> bool {
        let Some(l) = self.active_lease.as_ref() else {
            return false;
        };
        let Ok(mut left) = handed_on().lock() else {
            return false;
        };
        let Some(all) = left.get_mut(&format!(
            "{} {} {}",
            server_here(),
            l.project_hash,
            l.job_id
        )) else {
            return false;
        };
        let boxes = &l.boxes;
        let near = |c: &(i32, i32, i32)| {
            boxes.iter().any(|b| {
                c.0 >= b.x - 8 && c.0 <= b.east + 8 && c.2 >= b.z - 8 && c.2 <= b.south + 8
            })
        };
        let mine: Vec<_> = all.keys().filter(|c| near(c)).copied().collect();
        for c in &mine {
            all.remove(c);
            self.world.own_placed.insert(*c);
        }
        !mine.is_empty()
    }

    /// Something within 80 blocks was handed on less than 20 s ago: it may be this bot's to take down in a moment.
    fn handed_on_lately(&self) -> bool {
        let Some(key) = self.schem_key() else {
            return false;
        };
        let (me, now) = (self.pose.block_pos(), now_ms());
        let hole = opened().lock().is_ok_and(|all| {
            all.get(&key).is_some_and(|open| {
                open.iter().any(|(c, (t, n))| {
                    *n <= 4
                        && now <= *t + 20_000
                        && (c.0 - me.0).abs().max((c.2 - me.2).abs()) <= 400
                        && !self.as_wanted(*c)
                })
            })
        });
        hole || handed_on().lock().is_ok_and(|all| {
            all.get(&key).is_some_and(|left| {
                left.iter().any(|(c, t)| {
                    now <= *t + 20_000 && (c.0 - me.0).abs().max((c.2 - me.2).abs()) <= 80
                })
            })
        })
    }

    fn take_back_own_blocks(&mut self) {
        if let Some(own) = left_standing()
            .lock()
            .ok()
            .and_then(|mut left| left.remove(&self.home))
        {
            self.world.own_placed.extend(own);
        }
    }
}

pub async fn run_bot(
    cfg: BotRunConfig,
    cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
) -> Result<()> {
    let name = cfg.identity.username().to_owned();
    run_bot_for(&name, cfg, cancel, events, &mut None).await
}

/// A server that accepts the connection but never finishes the login counts as unreachable.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(90);

/// After a kick the next write fails before the kick itself is read. Prefer the server's reason, so a bot
/// that was kicked on purpose is not taken for one that lost its connection.
fn kick_or(err: anyhow::Error, rx: &mut mpsc::Receiver<Result<Vec<u8>>>) -> anyhow::Error {
    while let Ok(Ok(pkt)) = rx.try_recv() {
        let mut b = pkt.as_slice();
        if num(&mut b).is_ok_and(|id| id == CB_DISCONNECT) {
            return anyhow::anyhow!("play disconnect: {}", disconnect_reason(b));
        }
    }
    err
}

tokio::task_local! {
    /// The server the bot of this task is on (`server_id`).
    static SERVER: u32;
}

/// The launcher has bots on several servers at once, where the same cell is another place and every server has a job 1. What
/// the bots of one server share goes by this.
fn server_here() -> u32 {
    SERVER.try_with(|s| *s).unwrap_or(0)
}

fn server_id(host: &str, port: u16) -> u32 {
    static IDS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u32>>> =
        std::sync::LazyLock::new(Default::default);
    let mut ids = IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let next = ids.len() as u32 + 1;
    *ids.entry(format!("{}:{port}", host.to_lowercase()))
        .or_insert(next)
}

/// Runs one connection. `joined_at` is set once the server let the bot into the game.
pub(crate) async fn run_bot_for(
    viewer_id: &str,
    cfg: BotRunConfig,
    cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
    joined_at: &mut Option<Instant>,
) -> Result<()> {
    let server = server_id(&cfg.host, cfg.port);
    SERVER
        .scope(server, run_on(viewer_id, cfg, cancel, events, joined_at))
        .await
}

async fn run_on(
    viewer_id: &str,
    cfg: BotRunConfig,
    mut cancel: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<BotEvent>,
    joined_at: &mut Option<Instant>,
) -> Result<()> {
    let _ = events.send(BotEvent::Connecting);
    let (io, efficiency_ench_id) = tokio::select! {
        res = tokio::time::timeout(LOGIN_TIMEOUT, connect_play(&cfg, &events)) => res.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "the server did not finish the login")
        })??,
        _ = cancel.changed() => {
            let _ = events.send(BotEvent::Disconnected("Stopped by user".into()));
            return Ok(());
        }
    };
    *joined_at = Some(Instant::now());
    let compression = io.compression;
    let enc = io.enc;
    let mut dec = io.dec;
    let (rx_half, tx_half) = io.socket.into_split();
    // (a fill sends each bot thousands of small packets a second: read one by one, two calls each, a bot on a busy machine
    // fell behind, heard nothing for up to 26 s, and was dropped by the server under water)
    let mut rx_half = tokio::io::BufReader::with_capacity(256 * 1024, rx_half);
    let mut writer = WireWriter {
        compression,
        enc,
        tx: tx_half,
    };

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<Result<Vec<u8>>>(1024);
    tokio::spawn(async move {
        loop {
            let pkt = read_packet(&mut rx_half, compression, dec.as_mut()).await;
            let is_err = pkt.is_err();
            if pkt_tx.send(pkt).await.is_err() || is_err {
                break;
            }
        }
    });

    let mut state = WorkerState::new(viewer_id, &cfg, efficiency_ench_id, events.clone());
    state.take_back_own_blocks();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !state.done {
        tokio::select! {
            biased;
            _ = cancel.changed() => {
                let _ = events.send(BotEvent::Disconnected("Stopped by user".into()));
                return Ok(());
            }
            maybe_pkt = pkt_rx.recv() => {
                match maybe_pkt {
                    Some(Ok(pkt)) => {
                        if let Err(e) = state.handle_server_packet(&mut writer, pkt).await {
                            return Err(kick_or(e, &mut pkt_rx));
                        }
                        while !state.done {
                            match pkt_rx.try_recv() {
                                Ok(Ok(more)) => {
                                    if let Err(e) = state.handle_server_packet(&mut writer, more).await {
                                        return Err(kick_or(e, &mut pkt_rx));
                                    }
                                }
                                Ok(Err(e)) => return Err(e.context("play receive")),
                                Err(_) => break,
                            }
                        }
                    }
                    Some(Err(e)) => return Err(e.context("play receive")),
                    None => bail!("server closed connection"),
                }
            }
            _ = tick.tick() => {
                if let Err(e) = state.on_tick(&mut writer).await {
                    return Err(kick_or(e, &mut pkt_rx));
                }
            }
        }
    }
    Ok(())
}

/// True when the block under `feet` can be mined to drop one block: it is breakable and dry, and the bot
/// lands at most three blocks lower on something that is neither lava nor next to it.
/// A* budget for walking toward a target: enough to find a way across a river or around a hill
/// a few hundred blocks off (the search takes a few milliseconds).
const TRAVEL_NODES: usize = 20_000;

/// a repeat search toward a target the last one fell short of
const WIDE_NODES: usize = 60_000;

/// find_detour's: every cell a bot can stand on within some 200 blocks
const DETOUR_NODES: usize = 300_000;

/// A* node budget for a walk: 400 nodes a block of the way (at least 3000), up to `cap`. Searches toward a
/// dig target a few blocks off that cannot be reached spent the full 20 000 nodes, 6-12 ms each, and were
/// most of the Engine's CPU (16-bot trench profile).
fn path_budget(from: (i32, i32, i32), to: (i32, i32, i32), cap: usize) -> usize {
    let d = (from.0 - to.0).unsigned_abs()
        + (from.1 - to.1).unsigned_abs()
        + (from.2 - to.2).unsigned_abs();
    (d as usize * 400).clamp(3_000, cap)
}

/// Blocks a bridge from `here` toward the target takes to the next ground or wall at its height, or to the target; None
/// when the way is not all loaded. A diagonal step takes two.
fn blocks_to_cross(world: &World, here: (i32, i32, i32), target: [i32; 3]) -> Option<u32> {
    let (mut x, mut z, mut n) = (here.0, here.2, 0);
    while (x, z) != (target[0], target[2]) {
        let (sx, sz) = ((target[0] - x).signum(), (target[2] - z).signum());
        (x, z) = (x + sx, z + sz);
        world.get_block(x, here.1 - 1, z)?;
        if (-1..=1).any(|dy| world.is_solid(x, here.1 + dy, z)) {
            break;
        }
        n += if sx != 0 && sz != 0 { 2 } else { 1 };
    }
    Some(n)
}

fn dig_down_safe(world: &World, feet: (i32, i32, i32)) -> bool {
    let (x, y, z) = feet;
    let below = y - 1;
    if !world.is_solid(x, below, z)
        || world.is_unbreakable(x, below, z)
        || world.touches_fluid(x, below, z)
    {
        return false;
    }
    for d in 2..=4 {
        let ny = y - d;
        if world.info(x, ny, z).is_none() || world.is_lava(x, ny, z) {
            return false;
        }
        if world.is_solid(x, ny, z) {
            return true;
        }
    }
    false
}
