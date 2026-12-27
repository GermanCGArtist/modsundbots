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
use crate::inventory::{Inventory, SlotChoice, decode_login_entity_id};
use crate::movement::{self, Stepper, is_standable, look_at};
use crate::project::{Project, SectionWork, resolve_section_work};
use crate::protection::Protection;
use crate::protocol::{
    CB_ADD_ENTITY, CB_BLOCK_CHANGED_ACK, CB_BLOCK_UPDATE, CB_CHUNK_BATCH_FINISHED,
    CB_CONTAINER_CLOSE, CB_CONTAINER_SET_CONTENT, CB_CONTAINER_SET_SLOT, CB_CUSTOM_PAYLOAD,
    CB_DAMAGE_EVENT, CB_DISCONNECT, CB_ENTITY_POSITION_SYNC, CB_FORGET_LEVEL_CHUNK, CB_KEEP_ALIVE,
    CB_LEVEL_CHUNK_WITH_LIGHT, CB_LOGIN, CB_MOVE_ENTITY_POS, CB_MOVE_ENTITY_POS_ROT,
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

mod jobs;
mod tunnel;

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
    /// Short of air on a dive: up until it is back.
    surfacing: bool,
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
    /// The tunnel the last section was in, while the bot may still stand in it, and since when.
    left_tunnel: Option<(Vec<Box3>, u64)>,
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
            surfacing: false,
            bridge_step: None,
            climb_until: 0,
            sleep_beds: (Vec::new(), None),
            left_tunnel: None,
            job_need: Vec::new(),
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

    fn update_snapshot_active(&mut self, snapshot: &Value) {
        if let Some(jobs) = snapshot["jobs"].as_array() {
            let any_active = jobs
                .iter()
                .any(|j| matches!(j["status"].as_str(), Some("ACTIVE") | Some("PAUSED")));
            if any_active {
                self.seen_active_job = true;
            }
            self.server_has_active_jobs = any_active;
        }
    }

    fn apply_locks(&mut self, locks: Protection) {
        self.lock_boxes = locks.to_locks(&self.work_world.server);
        self.locks = locks;
        self.set_kept_boxes();
        if let (Some(pb), Some(lease)) = (&self.pending_break, &self.active_lease) {
            if !lease.assignment.permits(
                &self.work_world,
                &lease.chunk_key,
                lease.lease_epoch,
                now_ms(),
                Action::Break,
                pb.pos.0,
                pb.pos.1,
                pb.pos.2,
                &self.lock_boxes,
            ) {
                self.pending_break = None;
                self.stepper.clear_path();
            }
        }
    }

    /// Locked land and the project's protected areas: nothing is dug or placed there, on the way to work either.
    fn set_kept_boxes(&mut self) {
        // between two sections the last job's areas still hold: the bots fetch tools at the base then
        let hash = self
            .active_lease
            .as_ref()
            .map(|l| &l.project_hash)
            .or(self.base.as_ref().map(|(h, _)| h));
        let Some(project) = hash.and_then(|h| self.project_cache.get(h)) else {
            self.world.kept_boxes.clear();
            return;
        };
        let here = &self.work_world;
        let locked = self
            .lock_boxes
            .iter()
            .filter(|l| &l.world == here)
            .map(|l| Box3 {
                y: i32::MIN,
                top: i32::MAX,
                ..l.footprint
            });
        let protected = project
            .places
            .protected_areas
            .values()
            .flatten()
            .map(|b| Box3::from_bounds(*b));
        self.world.kept_boxes = locked.chain(protected).collect();
    }

    async fn handle_suite_message(&mut self, tx_wire: &mut WireWriter, raw: &str) -> Result<()> {
        let msg: Value = serde_json::from_str(raw)?;
        match msg["type"].as_str().unwrap_or("") {
            "suite_run" => {
                let case_id = msg["caseId"]
                    .as_str()
                    .context("suite_run missing caseId")?
                    .to_owned();
                let steps: Vec<SuiteStep> = serde_json::from_value(msg["steps"].clone())
                    .context("invalid suite_run steps")?;
                let monitors: SuiteMonitors = if msg["monitors"].is_object() {
                    serde_json::from_value(msg["monitors"].clone()).unwrap_or_default()
                } else {
                    SuiteMonitors::default()
                };
                self.active_lease = None;
                self.base = None;
                self.world.work_boxes = None;
                self.world.kept_boxes.clear();
                self.world.kept_names.clear();
                self.world.basins.clear();
                self.world.built = None;
                self.pending_break = None;
                self.path_target = None;
                self.stepper.clear_path();
                self.stepper.swim_up = false;
                self.inv.open_container = None;
                // Keep the tracked entities: the case's setup spawned its items and mobs before this
                // message, and the server announces an entity only once (removals still arrive).
                self.air_supply = 300;
                self.dist_accum = 0.0;
                self.last_pos = Some(self.pose.xyz);
                self.suite_bot = true;
                self.active_suite = Some(ActiveSuiteRun {
                    case_id: case_id.clone(),
                    steps: steps.into_iter().collect(),
                    monitors,
                    skipped: HashSet::new(),
                    mine_target: None,
                    clear_empty_since: None,
                    clear_empty_game: 0,
                    clear_idle_since: None,
                    skip_retried: false,
                    plugged_fluids: HashSet::new(),
                    seal_rounds: 0,
                    wait_until_tick: 0,
                    step_started_tick: self.tick_num,
                    start_pos: self.pose.xyz,
                    blocks_moved: 0,
                    deaths: 0,
                    pillar_wait_until: 0,
                    last_pillar_y: None,
                    mined_positions: Vec::new(),
                    pickup_wait_until: 0,
                    pickup_target_started: 0,
                    ignored_items: HashSet::new(),
                    pickup_item: None,
                    tried_water: false,
                    goto_best: f64::MAX,
                    goto_best_tick: 0,
                    detour: false,
                    detours: 0,
                    detour_after: 0,
                    water_wait_until: 0,
                    eating_until_tick: 0,
                    eating_start_food: 20,
                    eating_cooldown_until: 0,
                    last_attack_tick: 0,
                    kiting_until_tick: 0,
                    defend_clear_ticks: 0,
                    chest_idx: 0,
                    chest_open_sent_tick: 0,
                    chest_click_cooldown_until: 0,
                    last_dump_slot: None,
                    no_blocks_since: None,
                    arrived: None,
                    inside_since: None,
                    pickup_items_left: None,
                    take_start_count: None,
                    dump_start_count: None,
                    scaffolds_placed: Vec::new(),
                });
                crate::ledger::emit(
                    json!({"event":"suite_run","worker":self.name,"caseId":case_id}),
                );
            }
            "suite_abort" => {
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                self.close_container_if_open(tx_wire).await?;
                self.active_suite = None;
                self.stepper.clear_path();
                self.stepper.swim_up = false;
                self.path_target = None;
                self.set_sneak(tx_wire, false).await?;
            }
            "suite_exit" => {
                crate::ledger::emit(
                    json!({"event":"probe_passed","worker":self.name,"fleet":true,"suite":true}),
                );
                self.done = true;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_suite(&self, tx_wire: &mut WireWriter, msg: &Value) -> Result<()> {
        tx_wire
            .send(
                SB_CUSTOM_PAYLOAD,
                &[string(SUITE_CHANNEL), string(&msg.to_string())].concat(),
            )
            .await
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
                if !welcome.world_id.trim().is_empty() {
                    self.work_world =
                        WorkWorld::new(welcome.world_id.clone(), "minecraft:overworld")?;
                }
                self.apply_locks(welcome.locks);
                self.update_snapshot_active(&welcome.snapshot);
                if welcome.pending {
                    tx_wire
                        .send_fleet(&phase_ack_msg(self.locks.revision))
                        .await?;
                }
                self.welcome = true;
                self.emit(BotEvent::FleetWelcome {
                    world_id: self.work_world.server.clone(),
                    active_jobs: usize::from(self.server_has_active_jobs),
                });
            }
            "phase_sync" => {
                let locks: Protection = serde_json::from_value(body["locks"].clone())?;
                self.apply_locks(locks);
                tx_wire
                    .send_fleet(&phase_ack_msg(self.locks.revision))
                    .await?;
            }
            "fleet_snapshot" => {
                self.update_snapshot_active(body);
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
                    self.idle_streak += 1;
                    self.emit(BotEvent::Idle);
                    return Ok(());
                }
                self.idle_streak = 0;
                self.seen_active_job = true;
                self.server_has_active_jobs = true;

                let job_id = grant.job_id.context("work_lease missing jobId")?;
                let chunk_key = grant.chunk_key.context("work_lease missing chunkKey")?;
                let project_hash = grant.project_hash.unwrap_or_default();
                if let Some(pjson) = grant.project_json {
                    let proj: Project = serde_json::from_str(&pjson)
                        .context("failed to parse projectJson from work_lease")?;
                    if !project_hash.is_empty() {
                        note_areas(&project_hash, &proj);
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
                let new_project = self.base.as_ref().is_none_or(|(h, _)| *h != project_hash);
                if new_project {
                    let plan = BasePlan::from_project(proj);
                    crate::ledger::emit(
                        json!({"event":"base_plan","worker":self.name,"tools":plan.tools.0.len() + plan.tools.1.len(),
                               "scaffold":plan.scaffold.0.len() + plan.scaffold.1.len(),"dump":plan.dump.0.len() + plan.dump.1.len(),
                               "want":plan.want,"keep":plan.keep}),
                    );
                    if plan.restock && !plan.has_tools() {
                        self.emit(BotEvent::Log(
                            "This job has no tool chest or supply area: the bot gets no tools or food"
                                .into(),
                        ));
                    }
                    self.base = Some((project_hash.clone(), std::sync::Arc::new(plan)));
                }
                // work this Engine cannot do is handed back FAILED (an error here ended the worker)
                let mut refuse = None;
                // (a tunnel section's third number is no layer: its boxes come with the grant)
                let plain = match &grant.tunnel {
                    Some(_) => chunk_key
                        .rsplit_once(',')
                        .map_or(chunk_key.as_str(), |k| k.0),
                    None => chunk_key.as_str(),
                };
                let mut work = resolve_section_work(proj, plain).unwrap_or_else(|e| {
                    refuse = Some(format!("{e:#}"));
                    SectionWork::default()
                });
                if let Some(t) = &grant.tunnel {
                    work.boxes = t.boxes.iter().map(|b| Box3::from_bounds(*b)).collect();
                    if let Some((_, base)) = &mut self.base {
                        // light keeps the monsters out: torches come along from the base by default
                        if !base.want.iter().any(|(k, _)| k == "torch") {
                            std::sync::Arc::make_mut(base)
                                .want
                                .push(("torch".into(), 64));
                        }
                    }
                }
                let kind_upper = work.kind.to_ascii_uppercase();
                if refuse.is_none()
                    && !matches!(
                        kind_upper.as_str(),
                        "CLEAR_AREA"
                            | "CLEAR_TREES"
                            | "FILL_WATER"
                            | "MINE"
                            | "FLOOD"
                            | "DRAIN"
                            | "SCHEM_BUILD"
                            | "DUMP"
                            | "RESTOCK"
                            | "SCRIPT"
                    )
                {
                    refuse = Some(format!(
                        "Engine workers do not know the task kind {}",
                        work.kind
                    ));
                }
                self.world.basins = if kind_upper == "FLOOD" {
                    work.area_boxes.clone()
                } else {
                    Vec::new()
                };
                let assignment = Assignment {
                    world: self.work_world.clone(),
                    id: chunk_key.clone(),
                    revision: grant.lease_epoch,
                    expires_ms: grant.lease_expires_at_ms,
                    actions: [Action::Break, Action::Place].into_iter().collect(),
                    allowed: work.boxes.clone(),
                    excluded: Vec::new(),
                };
                crate::ledger::emit(
                    json!({"event":"lease_claimed","worker":self.name,"jobId":job_id,"chunkKey":chunk_key,"epoch":grant.lease_epoch}),
                );
                self.emit(BotEvent::LeaseClaimed {
                    job_id: job_id.clone(),
                    chunk_key: chunk_key.clone(),
                });
                self.world.work_boxes = Some(work.boxes.clone());
                // (a bot that had only filled so far knew no way out of the pit: it went up a pillar to the rim's height, three
                // off the rim, and down again until its trip timed out)
                if matches!(kind_upper.as_str(), "CLEAR_AREA" | "FILL_WATER") {
                    // (a tunnel has its own ways in and out, see `tunnel`)
                    self.set_way_area(if grant.tunnel.is_some() {
                        Vec::new()
                    } else {
                        work.area_boxes.clone()
                    });
                }
                self.world.foreign = other_areas(&work.boxes);
                let tunnel = grant.tunnel.as_ref().map(tunnel::TunnelWork::new);
                if let Some(t) = &tunnel {
                    self.world.dig_only = Some(t.area().to_vec());
                    self.left_tunnel = Some((t.area().to_vec(), self.tick_num));
                } else if let Some((area, since)) = &mut self.left_tunnel {
                    *since = self.tick_num;
                    self.world.dig_only = Some(area.iter().chain(&work.boxes).copied().collect());
                }
                // (the wait for work is no time stuck: a bot dug down on the spot the moment it got its next section)
                self.moved_at = (self.pose.xyz, self.tick_num);
                self.chase = None;
                self.target_since = None;
                self.active_lease = Some(ActiveLease {
                    job_id,
                    project_hash,
                    chunk_key,
                    kind: kind_upper,
                    lease_epoch: grant.lease_epoch,
                    assignment,
                    boxes: work.boxes,
                    skipped: HashSet::new(),
                    plug_given_up: HashSet::new(),
                    plug_chase: None,
                    spared: HashMap::new(),
                    own_since: None,
                    aim: None,
                    heading: None,
                    plugged_out: HashSet::new(),
                    started_tick: self.tick_num,
                    held_skip_tick: 0,
                    progress_tick: 0,
                    travel_best: (f64::MAX, self.tick_num),
                    travelling: false,
                    block: work.block,
                    mine_blocks: work.mine_blocks,
                    job: jobs::JobState::new(
                        refuse,
                        work.placement,
                        &work.schem_mode,
                        work.area_boxes,
                    ),
                    collect: Collect::default(),
                    tunnel,
                });
                self.world.kept_names = work
                    .preserve
                    .iter()
                    .map(|n| n.trim().trim_start_matches("minecraft:").to_owned())
                    .filter(|n| !n.is_empty())
                    .collect();
                if new_project {
                    self.world.built = None;
                }
                self.world.let_out = false;
                self.job_need.clear();
                self.set_kept_boxes();
                self.pending_break = None;
                self.path_target = None;
                self.stepper.clear_path();
            }
            "lease_renewal" => {
                let job = body["job"].as_str().unwrap_or("");
                let key = body["key"].as_str().unwrap_or("");
                let epoch = body["epoch"].as_i64().unwrap_or(0);
                let expires = body["expires"].as_i64().unwrap_or(0);
                if let Some(lease) = &mut self.active_lease {
                    if lease.job_id == job && lease.chunk_key == key && lease.lease_epoch == epoch {
                        lease.assignment.expires_ms = expires;
                    }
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
                    let chunk_key = body["chunkKey"].as_str().unwrap_or("");
                    crate::ledger::emit(
                        json!({"event":"chunk_done","worker":self.name,"chunkKey":chunk_key,"accepted":accepted}),
                    );
                    if accepted {
                        self.completed_chunks += 1;
                        self.emit(BotEvent::ChunkDone {
                            chunk_key: chunk_key.to_owned(),
                            completed: self.completed_chunks,
                        });
                    }
                    self.section_over = self.tick_num;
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
                bail!("Fleet error: {}", body);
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
        self.heard_tick = self.tick_num;
        let _t = crate::prof::PACKET.time();
        let mut b = packet.as_slice();
        let id = num(&mut b)?;
        crate::prof::packet_in(id as usize, packet.len());
        match id {
            CB_CHUNK_BATCH_FINISHED => {
                self.chunk_batches += 1;
                tx_wire
                    .send(SB_CHUNK_BATCH_RECEIVED, &8f32.to_be_bytes())
                    .await?;
            }
            CB_BLOCK_CHANGED_ACK => {
                let seq = num(&mut b)? as i32;
                self.acked_seq = self.acked_seq.max(seq);
                self.acked_tick = self.tick_num;
                self.lead.answered(seq);
                for g in self.gone_ahead.iter_mut().filter(|g| g.seq <= seq) {
                    g.acked.get_or_insert(self.tick_num);
                }
                if seq >= self.eat_seq {
                    self.eat_acked.get_or_insert(self.tick_num);
                }
                self.settle_placements(seq);
            }
            CB_BLOCK_UPDATE => {
                let (pos, state) = self.world.apply_block_update(b)?;
                self.gone_ahead.retain(|g| g.pos != pos);
                self.pending_places
                    .iter_mut()
                    .filter(|p| p.target == pos)
                    .for_each(|p| p.ahead_of = None);
                if registry::block_info(state).is_air()
                    && self.pending_break.as_ref().is_some_and(|pb| pb.pos == pos)
                {
                    let had_fall = self
                        .pending_break
                        .as_ref()
                        .is_some_and(|pb| pb.had_falling_above);
                    self.pending_break = None;
                    if had_fall {
                        self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
                    }
                    if let Some(s) = &mut self.active_suite {
                        if matches!(s.steps.front(), Some(SuiteStep::MineBlocks { .. }))
                            && !s.mined_positions.contains(&pos)
                        {
                            s.mined_positions.push(pos);
                        }
                    }
                }
            }
            CB_SECTION_BLOCKS_UPDATE => {
                let updated = self.world.apply_section_blocks_update(b)?;
                self.gone_ahead.retain(|g| !updated.contains(&g.pos));
                self.pending_places
                    .iter_mut()
                    .filter(|p| updated.contains(&p.target))
                    .for_each(|p| p.ahead_of = None);
                if self
                    .pending_break
                    .as_ref()
                    .is_some_and(|pb| self.world.is_air(pb.pos.0, pb.pos.1, pb.pos.2))
                {
                    let pb_pos = self.pending_break.as_ref().unwrap().pos;
                    let had_fall = self
                        .pending_break
                        .as_ref()
                        .is_some_and(|pb| pb.had_falling_above);
                    self.pending_break = None;
                    if had_fall {
                        self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
                    }
                    if let Some(s) = &mut self.active_suite {
                        if matches!(s.steps.front(), Some(SuiteStep::MineBlocks { .. }))
                            && !s.mined_positions.contains(&pb_pos)
                        {
                            s.mined_positions.push(pb_pos);
                        }
                    }
                }
            }
            CB_FORGET_LEVEL_CHUNK => {
                self.world.apply_forget_chunk(b)?;
            }
            CB_OPEN_SCREEN => {
                let _ = self.inv.apply_open_screen(b);
            }
            CB_CONTAINER_CLOSE => {
                let _ = self.inv.apply_container_close(b);
            }
            CB_CONTAINER_SET_CONTENT => {
                let _ = self.inv.apply_set_content(b);
            }
            CB_CONTAINER_SET_SLOT => {
                let _ = self.inv.apply_set_slot(b);
            }
            CB_SET_PLAYER_INVENTORY => {
                let _ = self.inv.apply_set_player_inventory(b);
            }
            CB_UPDATE_MOB_EFFECT => {
                let _ = self.inv.apply_update_mob_effect(self.entity_id, b);
            }
            CB_REMOVE_MOB_EFFECT => {
                let _ = self.inv.apply_remove_mob_effect(self.entity_id, b);
            }
            CB_CUSTOM_PAYLOAD => {
                let chan = text(&mut b)?;
                if chan == CHANNEL {
                    let msg: Value = serde_json::from_str(text(&mut b)?)?;
                    self.handle_fleet_envelope(tx_wire, msg).await?;
                } else if chan == SUITE_CHANNEL {
                    let payload = text(&mut b)?;
                    self.handle_suite_message(tx_wire, payload).await?;
                }
            }
            CB_DISCONNECT => {
                let [x, y, z] = self.pose.xyz;
                let mut below = Vec::new();
                for (dx, dz) in [(-0.3, -0.3), (-0.3, 0.3), (0.3, -0.3), (0.3, 0.3)] {
                    let c = (
                        (x + dx).floor() as i32,
                        (y - 0.5).floor() as i32,
                        (z + dz).floor() as i32,
                    );
                    let back = self
                        .put_back
                        .iter()
                        .rev()
                        .find(|b| b.0 == c)
                        .map(|b| self.tick_num - b.1);
                    below.push(json!([c, self.world.block_name(c.0, c.1, c.2), {"put_back": back, "own": self.world.own_placed.contains(&c),
                        "placing": self.pending_places.iter().any(|p| p.target == c)}]));
                }
                let reason = disconnect_reason(b);
                crate::ledger::emit(
                    json!({"event":"disconnected","worker":self.name,"reason":reason,"tick":self.tick_num,"pos":self.pose.xyz,"below":below,
                    "ground":self.stepper.on_ground,"held":self.held_ticks,"lead":self.lead.blocks(),"next":self.stepper.waypoints.front(),
                    "vy":self.stepper.vy,"moves":self.moves}),
                );
                bail!("play disconnect: {reason}")
            }
            CB_KEEP_ALIVE => {
                ensure!(b.len() == 8, "invalid keepalive");
                tx_wire.send(SB_KEEP_ALIVE, b).await?;
            }
            CB_LEVEL_CHUNK_WITH_LIGHT => {
                ensure!(b.len() > 8, "truncated chunk");
                let _t = crate::prof::CHUNK.time();
                self.world.apply_chunk_packet(b)?;
                self.chunk_seen = true;
            }
            CB_LOGIN => {
                self.joined = true;
                if let Ok(eid) = decode_login_entity_id(b) {
                    self.entity_id = eid;
                }
                let reg_bytes = [CHANNEL.as_bytes(), &[0u8], SUITE_CHANNEL.as_bytes()].concat();
                tx_wire
                    .send(
                        SB_CUSTOM_PAYLOAD,
                        &[string("minecraft:register"), reg_bytes].concat(),
                    )
                    .await?;
                let mode_str = match self.mode {
                    EngineMode::Worker => "WORKER",
                    EngineMode::JoinOnly => "OBSERVER",
                };
                tx_wire.send_fleet(&hello_msg(mode_str, &self.tags)).await?;
            }
            CB_PING => tx_wire.send(SB_PONG, b).await?,
            CB_PLAYER_POSITION => {
                let before = self.pose.xyz;
                // one a tick: at a join the server refused the answer itself and teleported again, at once, 3487 times a bot
                // within a second (it waits for the newest one only)
                let accept = self.pose.teleport(b)?;
                if self.accept_tick == Some(self.tick_num) {
                    self.late_accept = Some(accept);
                } else {
                    self.accept_tick = Some(self.tick_num);
                    tx_wire.send(SB_ACCEPT_TELEPORTATION, &accept).await?;
                }
                if self.trace && self.teleports % 50 == 5 {
                    crate::ledger::emit(
                        json!({"event":"teleport","worker":self.name,"before":before,"after":self.pose.xyz,
                            "sent":self.sent_pos,"n":self.teleports}),
                    );
                }
                self.positioned = true;
                self.teleports += 1;
                self.lead = Lead::default();
                // a move refused: on only when the server has ended the tick. It measures every move of a tick from
                // where the tick began, so off again at once is refused again: 64 bots on a server with ticks of
                // seconds were refused 1500 moves in 10 s and took 13 minutes for a job of one.
                if self.sent_pos.is_some() && stride() > 0.0 {
                    self.lead.gone = MAX_LEAD + 1.0;
                    self.mark_position(tx_wire).await?;
                }
                self.sent_pos = None;
                self.stepper.reset();
                self.stepper.careful = 20;
                self.pending_break = None;
                self.path_target = None;
                self.last_pos = Some(self.pose.xyz);
                self.emit(BotEvent::Position {
                    x: self.pose.xyz[0],
                    y: self.pose.xyz[1],
                    z: self.pose.xyz[2],
                });
            }
            CB_RESPAWN => {
                // said again after every death: until then, or for 3 s, the server ignores where the player goes. A bot
                // that walked off at once was put back, or kicked for floating where the server still had it
                if self.loaded {
                    tx_wire.send(SB_PLAYER_LOADED, &[]).await?;
                }
                self.pending_places.clear();
                self.sent_pos = None;
                self.stepper.reset();
                self.entities.clear();
                self.inv.open_container = None;
                self.air_supply = 300;
                self.pending_break = None;
                self.path_target = None;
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
            CB_SET_PASSENGERS => {
                let _ = self.entities.apply_set_passengers(b);
            }
            CB_ENTITY_POSITION_SYNC => {
                let _ = self.entities.apply_position_sync(b);
            }
            CB_TELEPORT_ENTITY => {
                let _ = self.entities.apply_teleport_entity(b);
            }
            CB_SET_ENTITY_DATA => {
                let _ = self.entities.apply_set_entity_data(
                    self.entity_id,
                    b,
                    &mut self.air_supply,
                    &mut self.living_flags,
                );
            }
            CB_DAMAGE_EVENT => {
                let id = crate::wire::read_varint_i32(&mut b)?;
                let _kind = num(&mut b)?;
                let cause = crate::wire::read_varint_i32(&mut b)? - 1;
                let direct = crate::wire::read_varint_i32(&mut b)? - 1;
                if self.fight.is_some_and(|f| f.0 == id) {
                    self.shots_since_hit = 0;
                }
                if let Some(b) = self.bout.as_mut().filter(|b| b.id == id) {
                    b.mob_hurt = Some(self.tick_num);
                }
                if id == self.entity_id {
                    let by = [cause, direct]
                        .into_iter()
                        .find_map(|i| self.entities.by_id.get(&i).filter(|e| e.is_hostile));
                    if let Some(m) = by {
                        self.hurt_by = Some((m.id, self.tick_num));
                    }
                    crate::ledger::emit(
                        json!({"event":"hurt","worker":self.name,"by":by.map(|m| m.name),"health":self.health,
                               "kind":_kind,"cause":cause,"direct":direct,
                               "pos":self.pose.xyz,"dist":by.map(|m| ((m.xyz[0]-self.pose.xyz[0]).powi(2)
                               +(m.xyz[1]-self.pose.xyz[1]).powi(2)+(m.xyz[2]-self.pose.xyz[2]).powi(2)).sqrt())}),
                    );
                }
            }
            CB_SET_HEALTH => {
                let before = self.health;
                self.health = read_f32(&mut b)?;
                if let Some(f) = &mut self.bout {
                    f.health_lost += (before - self.health).max(0.0);
                }
                self.food = num(&mut b)? as i32;
                self.emit(BotEvent::Health {
                    health: self.health,
                    food: self.food,
                });
                if self.health <= 0.0 {
                    if let Some(s) = &mut self.active_suite {
                        s.deaths += 1;
                    }
                    let by = self
                        .hurt_by
                        .and_then(|(i, _)| self.entities.by_id.get(&i))
                        .map(|m| m.name);
                    crate::ledger::emit(
                        json!({"event":"death","worker":self.name,"by":by,"pos":self.pose.xyz}),
                    );
                    self.end_bout("died");
                    self.world.note_death(
                        self.pose.xyz[0].floor() as i32,
                        self.pose.xyz[2].floor() as i32,
                    );
                    // the respawn point is clicked again: in a 4-bot run 27 of 32 deaths ended at the world
                    // spawn, 120 blocks from the base, so the first click had not held for most of them
                    // back to the section's drops after it, or they stay where they lie
                    let at = self.pose.block_pos();
                    let there = |b: &Box3| {
                        (b.x - 8..=b.east + 8).contains(&at.0)
                            && (b.z - 8..=b.south + 8).contains(&at.2)
                    };
                    if let Some(l) = self.active_lease.as_mut().filter(|l| {
                        l.kind == "CLEAR_AREA" && l.tunnel.is_none() && l.boxes.iter().any(there)
                    }) {
                        l.collect.back = Some((at, 0));
                    }
                    self.spawn_bed = None;
                    self.hurt_by = None;
                    self.fight = None;
                    self.bow_draw = None;
                    self.emit(BotEvent::Log("Respawning after death".into()));
                    self.shield_up = false;
                    tx_wire.send(SB_CLIENT_COMMAND, &var(0)).await?;
                }
            }
            CB_SET_TIME => {
                // game time (long), then the clocks: a count, and per clock its registry id, total ticks
                // (VarLong), partial tick and rate (floats); the overworld's is the first
                if b.len() > 8 {
                    self.game_time = i64::from_be_bytes(b[..8].try_into().unwrap());
                    let mut c = &b[8..];
                    if let Ok(n) = num(&mut c) {
                        if n > 0 {
                            if let (Ok(_id), Ok(t)) =
                                (num(&mut c), crate::wire::read_varlong_u64(&mut c))
                            {
                                if self.clock.is_none() {
                                    crate::ledger::emit(
                                        json!({"event":"clock","worker":self.name,"total":t as i64,"clocks":n,"len":b.len()}),
                                    );
                                }
                                self.clock = Some((t as i64, self.tick_num));
                            }
                        }
                    }
                }
            }
            CB_SET_HELD_SLOT => {
                let _ = self.inv.apply_set_held_slot(b);
                self.held_slot = i16::from(self.inv.held_hotbar);
            }
            _ => {}
        }

        if self.positioned && self.chunk_seen && self.joined && !self.loaded {
            tx_wire.send(SB_PLAYER_LOADED, &[]).await?;
            self.loaded = true;
            self.loaded_at = Some(Instant::now());
            self.emit(BotEvent::Connected);
            crate::ledger::emit(json!({"event":"ready","worker":self.name,"chunk":true}));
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
                    true,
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
                if (self.completed_chunks > 0 || self.seen_active_job)
                    && !self.server_has_active_jobs
                    && self.idle_streak >= 4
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
                if !to_bed && now >= self.next_claim && self.trip.is_none() {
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
                    } else if !self.step_off_island(tx_wire).await? {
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
                .oldest()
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

    async fn select_slot_choice(
        &mut self,
        tx_wire: &mut WireWriter,
        choice: SlotChoice,
    ) -> Result<u8> {
        match choice {
            SlotChoice::Hotbar(hb) => {
                if self.held_slot != i16::from(hb) {
                    self.held_slot = i16::from(hb);
                    self.inv.held_hotbar = hb;
                    tx_wire
                        .send(
                            SB_SET_CARRIED_ITEM,
                            &encode_set_carried_item(self.held_slot),
                        )
                        .await?;
                }
                Ok(hb)
            }
            SlotChoice::SwapFromInv {
                inv_slot,
                hotbar_slot,
            } => {
                tx_wire
                    .send(
                        SB_CONTAINER_CLICK,
                        &encode_swap_to_hotbar(
                            self.inv.state_id,
                            i16::from(inv_slot),
                            hotbar_slot as i8,
                        ),
                    )
                    .await?;
                self.inv.apply_local_swap(inv_slot, hotbar_slot);
                if self.held_slot != i16::from(hotbar_slot) {
                    self.held_slot = i16::from(hotbar_slot);
                    self.inv.held_hotbar = hotbar_slot;
                    tx_wire
                        .send(
                            SB_SET_CARRIED_ITEM,
                            &encode_set_carried_item(self.held_slot),
                        )
                        .await?;
                }
                Ok(hotbar_slot)
            }
        }
    }

    async fn close_container_if_open(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if let Some(cid) = self.inv.open_container_id() {
            tx_wire
                .send(SB_CONTAINER_CLOSE, &encode_container_close(cid as i32))
                .await?;
            self.inv.open_container = None;
        }
        Ok(())
    }

    /// The server handled every click up to `seq`; the block updates of those it accepted came before this. A
    /// cell still open was refused (out of reach, someone in the way): the server took no item and sends no slot
    /// update, so the one counted off comes back. Without that a build with exactly enough blocks ended one
    /// short, and fill_water ran "out of blocks" with one left.
    fn settle_placements(&mut self, seq: i32) {
        let (done, open): (Vec<_>, Vec<_>) =
            self.pending_places.drain(..).partition(|p| p.seq <= seq);
        self.pending_places = open;
        for p in done {
            // counted as placed when it was sent, and the server never said what is there now: refused
            if let Some(before) = p.ahead_of {
                self.world
                    .set_block(p.target.0, p.target.1, p.target.2, before);
            }
            let accepted = self.world.is_solid(p.target.0, p.target.1, p.target.2);
            if self.trace_clicks {
                crate::ledger::emit(
                    json!({"event":"place_settled","worker":self.name,"seq":p.seq,"target":p.target,"accepted":accepted}),
                );
            }
            if accepted {
                self.refused_run = 0;
            } else {
                self.refused_run += 1;
                self.inv.give_back_hotbar(p.hotbar, p.item);
            }
        }
    }

    async fn try_place_block(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
        preferred: Option<&str>,
    ) -> Result<PlaceOutcome> {
        self.try_place_block_opts(tx_wire, target, preferred, false)
            .await
    }

    async fn try_place_block_opts(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
        preferred: Option<&str>,
        exact_only: bool,
    ) -> Result<PlaceOutcome> {
        if self.tick_num < self.place_cooldown_until {
            return Ok(PlaceOutcome::Cooldown);
        }
        let now = self.tick_num;
        if self.refused_run >= 4
            && self.pending_places.is_empty()
            && self.inv.open_container.is_none()
        {
            // nothing goes down any more, wherever: the bot holds something else than it thinks (a stack counted one too
            // many: each refused click gave the block back that was not there)
            self.refused_run = 0;
            self.held_slot = -1;
            tx_wire
                .send(SB_CONTAINER_CLICK, &encode_resync(self.inv.state_id))
                .await?;
            crate::ledger::emit(
                json!({"event":"resync","worker":self.name,"target":[target.0,target.1,target.2],"held":self.inv.held_hotbar,
                "count":self.inv.slots[36 + usize::from(self.inv.held_hotbar.min(8))].as_ref().map(|i| i.count)}),
            );
            self.place_cooldown_until = now + 10;
            return Ok(PlaceOutcome::Cooldown);
        }
        if self
            .pending_places
            .iter()
            .any(|p| now >= p.sent_tick + ACTION_ACK_TICKS)
        {
            for p in self
                .pending_places
                .iter()
                .filter(|p| now >= p.sent_tick + ACTION_ACK_TICKS)
            {
                if let Some(before) = p.ahead_of {
                    self.world
                        .set_block(p.target.0, p.target.1, p.target.2, before);
                }
            }
            self.pending_places
                .retain(|p| now < p.sent_tick + ACTION_ACK_TICKS);
        }
        if self.world.is_solid(target.0, target.1, target.2) {
            return Ok(PlaceOutcome::Placed);
        }
        if self.pending_places.iter().any(|p| p.target == target) {
            // a second click on a cell whose first one is still on its way is refused by the server
            return Ok(PlaceOutcome::Cooldown);
        }
        if self.world.is_protected(target.0, target.1, target.2)
            || (!exact_only
                && self
                    .world
                    .would_shut_container(target.0, target.1, target.2))
        {
            return Ok(PlaceOutcome::NoSupport);
        }
        let Some((sup, face)) = self.world.find_place_support(target.0, target.1, target.2) else {
            return Ok(PlaceOutcome::NoSupport);
        };
        let choice_opt = if exact_only {
            preferred.and_then(|p| self.inv.find_exact_placeable_block(p))
        } else {
            self.inv.find_placeable_block(preferred)
        };
        let Some(choice) = choice_opt else {
            // the last block may come back: the server has not answered its placement yet
            return Ok(if self.pending_places.is_empty() {
                PlaceOutcome::NoBlocks
            } else {
                PlaceOutcome::Cooldown
            });
        };

        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        // the server measures from the eye to the clicked block's nearest point (4.5 plus a 1.0 buffer);
        // to its centre, a cell at a pool's floor was out of reach from the surface
        if dist_to_block(ex, ey, ez, sup.0, sup.1, sup.2) > dig_reach() {
            return Ok(PlaceOutcome::TooFar);
        }

        let pmin_x = self.pose.xyz[0] - 0.30;
        let pmax_x = self.pose.xyz[0] + 0.30;
        let pmin_y = self.pose.xyz[1];
        let pmax_y = self.pose.xyz[1] + 1.80;
        let pmin_z = self.pose.xyz[2] - 0.30;
        let pmax_z = self.pose.xyz[2] + 0.30;
        let overlaps = pmax_x > f64::from(target.0)
            && pmin_x < f64::from(target.0 + 1)
            && pmax_y > f64::from(target.1)
            && pmin_y < f64::from(target.1 + 1) + 0.02
            && pmax_z > f64::from(target.2)
            && pmin_z < f64::from(target.2 + 1);
        // no pillar out through a tunnel's roof
        if overlaps && self.world.off_tunnel(target.0, target.1 + 1, target.2) {
            return Ok(PlaceOutcome::NoSupport);
        }
        // (a torch goes in the cell the bot stands in)
        if overlaps && !(exact_only && preferred == Some("torch")) {
            if self.stepper.on_ground {
                let off = ((f64::from(target.0) + 0.5 - self.pose.xyz[0]).powi(2)
                    + (f64::from(target.2) + 0.5 - self.pose.xyz[2]).powi(2))
                .sqrt();
                if off > 0.15
                    && target.0 == self.pose.block_pos().0
                    && target.2 == self.pose.block_pos().2
                {
                    // off-centre against a wall the jump's box clips the wall and the player never rises:
                    // centre on the cell first
                    if !self.stepper.has_path() {
                        self.stepper.set_path(vec![self.pose.block_pos()]);
                        self.path_target = None;
                    }
                } else if self.cell_taken(target)
                    && self
                        .bots_in(target)
                        .iter()
                        .any(|p| p[1] > self.pose.xyz[1] + 0.01)
                {
                    // another bot pillars in this cell: up together with it, on its next jump (each on its own jump, one
                    // of the two always stood in the cell, and the server refused every block: S1 Airport)
                } else if !self
                    .world
                    .is_solid(target.0, self.pose.block_pos().1 + 2, target.2)
                {
                    // (with a block over the head the jump cannot rise: no jump, and no hold on breaking
                    // that block either)
                    self.stepper.trigger_jump();
                    self.pillar_jump_until = self.tick_num + 12;
                }
            }
            return Ok(PlaceOutcome::NeedJumpWait);
        }
        let me = self.pose.block_pos();
        // (one that waits for work there never jumps: it is asked to walk off. Two bots stood under such a one for minutes)
        if (me.0, me.2) == (target.0, target.2) && self.cell_taken(target) {
            return Ok(PlaceOutcome::NeedJumpWait);
        }
        if self
            .world
            .info(target.0, target.1, target.2)
            .is_some_and(|b| b.is_kelp())
        {
            // (the server puts no block into kelp)
            self.drive_break(tx_wire, target).await?;
            return Ok(PlaceOutcome::Cooldown);
        }

        let hb = self.select_slot_choice(tx_wire, choice).await?;
        let cursor = match face {
            Direction::Up => [0.5f32, 1.0, 0.5],
            Direction::Down => [0.5, 0.0, 0.5],
            Direction::North => [0.5, 0.5, 0.0],
            Direction::South => [0.5, 0.5, 1.0],
            Direction::West => [0.0, 0.5, 0.5],
            Direction::East => [1.0, 0.5, 0.5],
        };
        let (yaw, pitch) = look_at(
            ex,
            ey,
            ez,
            f64::from(sup.0) + f64::from(cursor[0]),
            f64::from(sup.1) + f64::from(cursor[1]),
            f64::from(sup.2) + f64::from(cursor[2]),
        );
        self.pose.angles = [yaw, pitch];
        self.block_seq += 1;
        tx_wire
            .send(
                SB_USE_ITEM_ON,
                &encode_use_item_on(
                    0,
                    sup.0,
                    sup.1,
                    sup.2,
                    face,
                    cursor,
                    false,
                    false,
                    self.block_seq,
                ),
            )
            .await?;
        tx_wire.send(SB_PUNCH, &[]).await?;
        if self.trace_clicks {
            crate::ledger::emit(
                json!({"event":"place_click","worker":self.name,"seq":self.block_seq,"target":target,"support":sup,
                "pos":self.pose.xyz,"hotbar":hb,"held":self.inv.slots[36 + usize::from(hb)].as_ref().map(|i| i.count)}),
            );
        }
        let mut ahead_of = None;
        if let Some(item) = self.inv.consume_one_hotbar(hb) {
            self.last_place_tick = self.tick_num;
            // the cell counts as built at once: the next block may stand on it in the same tick (the server works
            // through the clicks in order and has no limit on them)
            if fast() {
                let block = registry::item_info(item.0.item_id)
                    .and_then(|i| registry::find_block_by_name(i.name));
                if let (Some(b), Some(before)) =
                    (block, self.world.get_block(target.0, target.1, target.2))
                {
                    self.world
                        .set_block(target.0, target.1, target.2, b.start_id);
                    ahead_of = Some(before);
                    self.acted_now = true;
                }
            }
            self.pending_places.push(PendingPlace {
                seq: self.block_seq,
                target,
                hotbar: hb,
                item,
                sent_tick: self.tick_num,
                ahead_of,
            });
        }
        self.place_cooldown_until = if ahead_of.is_some() {
            self.tick_num
        } else {
            self.tick_num + 3
        };
        if self.pillar_jump_until > self.tick_num {
            self.pillar_next_until = self.tick_num + 20;
        }
        self.pillar_jump_until = 0;
        if self.active_suite.is_none() {
            self.world.own_placed.insert(target);
        }
        // every block placed while felling trees is scaffolding to take down at the end (the fallbacks
        // place pillar blocks and steps the step itself never sees). In a build the ones that are not what
        // the plan wants there are taken out again.
        if let Some(s) = &mut self.active_suite {
            if matches!(
                s.steps.front(),
                Some(SuiteStep::ClearTrees { .. } | SuiteStep::SchemBuild { .. })
            ) && !s.scaffolds_placed.contains(&target)
            {
                s.scaffolds_placed.push(target);
            }
        }
        Ok(PlaceOutcome::Placed)
    }

    /// Whether a dig of this block may end at 70 % and count as gone at once. The server takes a stop at 70 % of the
    /// dig as finished and breaks any number of blocks a tick that one tick of digging breaks. MANHATTAN_FAST=0 keeps
    /// the bots to what the normal client does (a server with an anti-cheat). Clearing, trees and
    /// ores only: the other kinds of work finish on what the world says and do not wait for the server's word. A block
    /// it refused once is dug normally.
    fn hurried(&self, target: (i32, i32, i32)) -> bool {
        fast()
            && !self.break_failures.contains_key(&target)
            && (self
                .active_lease
                .as_ref()
                .is_some_and(|l| matches!(l.kind.as_str(), "CLEAR_AREA" | "CLEAR_TREES" | "MINE"))
                || self.active_suite.as_ref().is_some_and(|s| {
                    matches!(
                        s.steps.front(),
                        Some(SuiteStep::ClearArea { .. } | SuiteStep::ClearTrees { .. })
                    )
                }))
    }

    /// The dig of `pos` is through as far as the bot is concerned; the server's word comes later.
    fn go_ahead(&mut self, pos: (i32, i32, i32), state: u32, full: u64) {
        if self.world.has_falling_above(pos.0, pos.1, pos.2)
            || registry::block_info(state).is_falling()
        {
            self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
        }
        self.gone_ahead.push(GoneAhead {
            pos,
            state,
            seq: self.block_seq,
            sent_tick: self.tick_num,
            acked: None,
            full,
        });
        self.world.set_block(pos.0, pos.1, pos.2, 0);
        self.pending_break = None;
        self.last_dig_tick = self.tick_num;
        self.acted_now = true;
    }

    /// Too many digs the server has not answered: wait for it. It answers at the end of a tick and handles every packet it
    /// has before that, so without a limit the digs of 64 bots make a slow tick longer still.
    fn far_ahead(&self) -> bool {
        self.gone_ahead.len() >= digs_ahead()
            && self.gone_ahead.iter().filter(|g| g.acked.is_none()).count() >= digs_ahead()
    }

    /// Puts back the blocks the server did not break, and holds the end of the work until it has answered for all.
    fn check_gone_ahead(&mut self) {
        let now = self.tick_num;
        let mut i = 0;
        while i < self.gone_ahead.len() {
            let g = &self.gone_ahead[i];
            let refused = g
                .acked
                .is_some_and(|t| now > t + 4 && now > g.sent_tick + g.full + 6)
                || now > g.sent_tick + ACTION_ACK_TICKS;
            if !refused {
                i += 1;
                continue;
            }
            let g = self.gone_ahead.swap_remove(i);
            if self.world.is_air(g.pos.0, g.pos.1, g.pos.2) {
                self.world.set_block(g.pos.0, g.pos.1, g.pos.2, g.state);
                self.put_back.push_back((g.pos, now));
                if self.put_back.len() > 200 {
                    self.put_back.pop_front();
                }
                self.break_failures.entry(g.pos).or_insert(0);
                crate::ledger::emit(
                    json!({"event":"dig_refused","worker":self.name,"target":g.pos,"full":g.full,
                    "waited":now - g.sent_tick,"pos":self.pose.xyz}),
                );
            }
        }
        if !self.gone_ahead.is_empty() || self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            self.settle_until_tick = self.settle_until_tick.max(now + 2);
        }
    }

    /// Fills one fluid cell beside or over this block, so that it can be dug. At most five of them, then it is dry.
    async fn dry_off(
        &mut self,
        tx_wire: &mut WireWriter,
        b: (i32, i32, i32),
    ) -> Result<Option<(i32, i32, i32)>> {
        let me = self.pose.block_pos();
        for (dx, dy, dz) in [(0, 1, 0), (1, 0, 0), (0, 0, 1), (-1, 0, 0), (0, 0, -1)] {
            let c = (b.0 + dx, b.1 + dy, b.2 + dz);
            if !self.world.is_fluid(c.0, c.1, c.2)
                || (c.0, c.2) == (me.0, me.2) && (0..=1).contains(&(c.1 - me.1))
            {
                continue;
            }
            if matches!(
                self.try_place_block(tx_wire, c, None).await?,
                PlaceOutcome::Placed
            ) {
                // (not in own_placed: taking it down would let the water back)
                self.world.own_placed.remove(&c);
                return Ok(Some(c));
            }
        }
        Ok(None)
    }

    /// Afloat outside the section with nothing to plug: to the nearest dry cell by the job. True while on the way there;
    /// a new try every 5 s at most.
    fn go_ashore(&mut self, feet: (i32, i32, i32)) -> bool {
        if self.tick_num < self.ashore_until && self.ashore_walk {
            self.ashore_walk = self.stepper.has_path();
            return self.ashore_walk;
        }
        let Some(lease) = self.active_lease.as_ref() else {
            return false;
        };
        if self.tick_num < self.ashore_until
            || lease.plug_chase.is_some()
            || in_any_box(&lease.boxes, feet.0, feet.1, feet.2)
            || !near_boxes(&lease.boxes, feet, UPSTREAM)
        {
            return false;
        }
        self.ashore_until = self.tick_num + 100;
        let way = shore_path(
            &self.world,
            &lease.boxes,
            nearest_standable(&self.world, feet),
        );
        self.ashore_walk = way.is_some();
        if let Some(way) = way {
            crate::ledger::emit(
                json!({"event":"ashore","worker":self.name,"pos":self.pose.xyz,"to":way.last().map(|c| [c.0,c.1,c.2])}),
            );
            self.stepper.set_path(way);
            self.path_target = None;
        }
        self.ashore_walk
    }

    /// The way to the nearest cell a pillar leads out of, and up there. False when there is none.
    fn start_climb_out(&mut self) -> bool {
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let exit = |x: i32, y: i32, z: i32| shaft_exit(&self.world, (x, y, z)).is_some();
        let Some(way) = movement::find_path(&self.world, start, exit, |_, _, _| 0, 1500) else {
            return false;
        };
        let foot = way.last().copied().unwrap_or(start);
        let Some(off) = shaft_exit(&self.world, foot)
            .filter(|o| (o.1 - foot.1) as u32 <= self.inv.count_placeable())
        else {
            return false;
        };
        crate::ledger::emit(
            json!({"event":"climb_out","worker":self.name,"pos":self.pose.xyz,"foot":[foot.0,foot.1,foot.2],
            "to":[off.0,off.1,off.2]}),
        );
        self.climb_out = Some(((foot.0, foot.2), off, self.tick_num + 400));
        self.stepper.set_path(way);
        self.path_target = None;
        true
    }

    /// In a hole with no way out on foot.
    fn in_pocket(&self) -> bool {
        let f = nearest_standable(&self.world, self.pose.block_pos());
        let out =
            |x: i32, y: i32, z: i32| (x - f.0).abs() + (z - f.2).abs() > 4 || (y - f.1).abs() > 2;
        movement::find_path(&self.world, f, out, |_, _, _| 0, 400).is_none()
    }

    /// Under a roof it may not break (the base's floor over a creeper's hole): to the nearest place that is open above, and up
    /// a pillar there. It stood under the roof and tried the same block for good. True when it used the tick.
    async fn step_climb_out(
        &mut self,
        tx_wire: &mut WireWriter,
        here: (i32, i32, i32),
        target: [i32; 3],
    ) -> Result<bool> {
        if self.climb_out.is_none_or(|c| self.tick_num > c.2) {
            self.climb_out = None;
            let over = (here.0, here.1 + 2, here.2);
            let shut = self.world.is_solid(over.0, over.1, over.2)
                && (self.world.is_unbreakable(over.0, over.1, over.2)
                    || self.world.touches_fluid(over.0, over.1, over.2));
            // (or walls that take 3 s a block, without a pickaxe: a minute for steps out of a shaft, 5 s on a pillar)
            let slow = |c: (i32, i32, i32)| {
                self.world.is_solid(c.0, c.1, c.2)
                    && self
                        .world
                        .get_block(c.0, c.1, c.2)
                        .is_some_and(|st| self.inv.best_tool_for(st, true, false).1 > 60)
            };
            let ahead = (
                here.0 + (target[0] - here.0).signum(),
                here.2 + (target[2] - here.2).signum(),
            );
            let shut =
                shut || slow((ahead.0, here.1, ahead.1)) && slow((ahead.0, here.1 + 1, ahead.1));
            if target[1] <= here.1
                || !shut
                || self.tick_num % 20 != 0
                || !self.inv.has_placeable_block(None)
            {
                return Ok(false);
            }
            return Ok(self.start_climb_out());
        }
        let Some((column, off, _)) = self.climb_out else {
            return Ok(false);
        };
        if here == off || (here.0, here.2) != column && !self.stepper.has_path() {
            // out, or pushed off its way
            self.climb_out = None;
            return Ok(false);
        }
        if (here.0, here.2) == column {
            if here.1 >= off.1 {
                if !self.stepper.has_path() {
                    self.stepper.set_path(vec![off]);
                    self.path_target = None;
                }
            } else {
                self.stepper.clear_path();
                let cell = self.pillar_target_cell(here.0, here.2);
                if matches!(
                    self.try_place_block(tx_wire, cell, None).await?,
                    PlaceOutcome::Placed
                ) {
                    self.pillar_cells.insert(cell);
                }
            }
        }
        Ok(true)
    }

    /// Walled in on all four sides, and this is a block round the bot with no lava at it: it may dig there, water or not.
    /// (Among the blocks it had plugged the water with, a bot stood in a hole one block wide until the job timed out: no
    /// room to jump, and every side 'wet'.)
    fn boxed_in(&self, target: (i32, i32, i32)) -> bool {
        let f = self.pose.block_pos();
        // (in lava already, the block over the head is the way out)
        if target == (f.0, f.1 + 2, f.2) && self.world.is_lava(f.0, f.1, f.2) {
            return true;
        }
        let solid = |x: i32, y: i32, z: i32| self.world.is_solid(x, y, z);
        let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
        let near = (target.0 - f.0).abs() + (target.2 - f.2).abs() <= 1
            && (0..=2).contains(&(target.1 - f.1));
        let lava = [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
            .iter()
            .any(|d| {
                self.world
                    .is_lava(target.0 + d.0, target.1 + d.1, target.2 + d.2)
            });
        // (a step up counts as a way out only with room to jump)
        let roof = solid(f.0, f.1 + 2, f.2);
        if !near || lava {
            return false;
        }
        let walled = sides.iter().all(|(dx, dz)| {
            let (x, z) = (f.0 + dx, f.2 + dz);
            solid(x, f.1 + 1, z) || solid(x, f.1, z) && (roof || solid(x, f.1 + 2, z))
        });
        // or a pocket of a few cells with no way out of it
        walled
            || movement::find_path(
                &self.world,
                f,
                |x, y, z| (x - f.0).abs() + (z - f.2).abs() > 4 || (y - f.1).abs() > 2,
                |_, _, _| 0,
                400,
            )
            .is_none()
    }

    async fn drive_break(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
    ) -> Result<DigResult> {
        DUG.store(true, std::sync::atomic::Ordering::Relaxed);
        let (bx, by, bz) = target;
        let state = self.world.get_block(bx, by, bz).unwrap_or(0);
        let kelp = registry::block_info(state).is_kelp();
        if registry::block_info(state).is_air() || (registry::block_info(state).is_fluid() && !kelp)
        {
            if let Some(old) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }
            return Ok(DigResult::Done);
        }
        if registry::block_info(state).is_unbreakable() || self.world.is_unbreakable(bx, by, bz) {
            return Ok(DigResult::Unbreakable);
        }
        // a tunnel is dug from inside, not from the top of a jump over its roof
        let feet = self.pose.block_pos();
        if self.world.off_tunnel(feet.0, feet.1, feet.2) && !self.world.own_placed.contains(&target)
        {
            return Ok(DigResult::OutOfReach);
        }
        if self.world.let_out {
            self.opens_build(target);
        }
        // Fleet work never opens a fluid: a block with fluid beside or over it holds that fluid back.
        // Travel, unstick and pillar digs broke the floor of a lava pool over the dug trench and the lava
        // ran over the trench floor (and killed bots). The fluid is plugged first; then the block is dry.
        // (a tree job's log in a pond is cut: the water fills the gap and nothing under it is dug. Refused, the bot
        // floated beside the log for good; logs beside lava stay)
        let pond_log = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_TREES" && in_any_box(&l.boxes, bx, by, bz))
            && self
                .world
                .block_name(bx, by, bz)
                .is_some_and(|n| n.ends_with("_log") || n.ends_with("_wood"))
            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                .iter()
                .any(|d| {
                    self.world
                        .info(bx + d.0, by + d.1, bz + d.2)
                        .is_some_and(|b| b.is_lava())
                });
        // (nor its own pillar out of the basin it floods)
        let own_in_basin = self.world.own_placed.contains(&target)
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.kind == "FLOOD");
        // (short of air, or with the head in a block, the bot digs itself free whatever is beside it)
        let free = (self.surfacing || target == self.eye_cell())
            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                .iter()
                .any(|d| self.world.is_lava(bx + d.0, by + d.1, bz + d.2));
        // (outside its section, hanging gravel that would come down and open one is left alone too)
        let opens = self.world.touches_fluid_side_or_top(bx, by, bz)
            || self
                .active_lease
                .as_ref()
                .is_some_and(|l| !in_any_box(&l.boxes, bx, by, bz))
                && self.world.loosens_fluid(target, true);
        // (nor a plug in the only way into a tunnel)
        let door = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .is_some_and(|t| t.door == Some(target));
        // (nor the way in from the water outside: once in, the bot closes the opening behind it)
        let way_in = self.in_wet_opening()
            && in_any_box(&self.active_lease.as_ref().unwrap().boxes, bx, by, bz)
            && !tunnel::lava_by(&self.world, target);
        if self.active_lease.is_some()
            && !free
            && !kelp
            && !pond_log
            && !own_in_basin
            && !door
            && !way_in
            && opens
            && self.wade != Some(target)
            && !self.boxed_in(target)
        {
            if let Some(old) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }
            return Ok(DigResult::Wet);
        }
        if self.tick_num < self.pillar_jump_until
            && !self
                .pending_break
                .as_ref()
                .is_some_and(|pb| pb.pos == target)
            && dist_to_block(
                self.pose.xyz[0],
                self.pose.xyz[1] + 1.62,
                self.pose.xyz[2],
                bx,
                by,
                bz,
            ) > 3.0
        {
            // a far target only comes in reach at the top of the jump: let the jump place its block first
            return Ok(DigResult::OutOfReach);
        }

        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let tx = f64::from(bx) + 0.5;
        let ty = f64::from(by) + 0.5;
        let tz = f64::from(bz) + 0.5;
        // the server measures reach from the eye to the block's nearest point (range 4.5 plus a 1.0 buffer).
        // Start within the client's 4.5, keep a break going within 5.2: a bot that jumps to pillar would
        // otherwise start it at the top of the jump and abort it on landing, forever
        let breaking_this = self
            .pending_break
            .as_ref()
            .is_some_and(|pb| pb.pos == target);
        let reach = if breaking_this {
            dig_reach().max(5.2)
        } else {
            dig_reach()
        };
        if dist_to_block(ex, ey, ez, bx, by, bz) > reach {
            // keep a break of another block that is in reach: the fallbacks that get us closer (dig down,
            // carve steps, mine overhead) started it, and they run right after this
            let keep = self.pending_break.as_ref().is_some_and(|pb| {
                pb.pos != target && dist_to_block(ex, ey, ez, pb.pos.0, pb.pos.1, pb.pos.2) <= 5.2
            });
            if !keep {
                if let Some(old) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, old.pos).await?;
                }
            }
            return Ok(DigResult::OutOfReach);
        }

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

        // the server weighs the break by the player's state when the stop arrives: off the ground or in
        // water mining is 5x slower each, and a stop sent by the on-ground count failed and restarted 16
        // ticks later (4-bot trench: 284 dirt retries, 4x the expected time, bots on pillars and in water)
        let need_now = if self
            .pending_break
            .as_ref()
            .is_some_and(|pb| pb.pos == target && pb.expected_ticks > 1)
            && (!self.stepper.on_ground || self.stepper.in_water)
        {
            let (_, p) =
                self.inv
                    .best_progress_for(state, self.stepper.on_ground, self.stepper.in_water);
            Some(
                if self.pending_break.as_ref().is_some_and(|pb| pb.hurried) {
                    hurried_ticks(p)
                } else {
                    self.inv
                        .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water)
                        .1
                },
            )
        } else {
            None
        };
        let full = self
            .inv
            .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water)
            .1;
        let steady = self.stepper.on_ground && !self.stepper.in_water;
        if let Some(pb) = &mut self.pending_break {
            let elapsed = self.tick_num - pb.started_tick;
            // begun afloat, and now it stands in the dry: the server counts all of it at the speed it has at the end. It
            // went on for the 3 minutes that stone takes under water, where 7 seconds were enough
            let need = if pb.hurried {
                hurried_ticks(self.inv.best_progress_for(state, true, false).1)
            } else {
                full
            };
            if steady && !pb.stop_sent && need.saturating_mul(4) < pb.expected_ticks {
                pb.expected_ticks = need.max(2);
            }
            let expected_now = need_now.map_or(pb.expected_ticks, |n| n.max(pb.expected_ticks));
            if pb.expected_ticks <= 1 && !pb.hurried {
                if elapsed >= 5 {
                    pb.expected_ticks = 6;
                }
                return Ok(DigResult::Breaking);
            }
            if elapsed >= expected_now && !pb.stop_sent {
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
                pb.seq = self.block_seq;
                if pb.hurried {
                    self.go_ahead(target, state, full);
                }
            } else if elapsed >= expected_now + 16
                && elapsed < expected_now + ACTION_ACK_TICKS
                && (self.acked_seq < pb.seq || self.tick_num < self.acked_tick + 16)
            {
                // The server has not got to this dig yet (or only just): a server that stalls for seconds is
                // no reason to give the block up. Four such 'failures' in a stall marked it unbreakable.
            } else if elapsed >= expected_now + 16 {
                let fails = self.break_failures.entry(target).or_insert(0);
                *fails = fails.saturating_add(1);
                let retries = pb.retries.max(*fails);
                let pb_expected = pb.expected_ticks;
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
                crate::ledger::emit(
                    json!({"event":"break_retry","worker":self.name,"target":[bx,by,bz],"retries":retries,
                        "block":self.world.block_name(bx,by,bz),"expected":pb_expected,"elapsed":elapsed,
                        "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"ground":self.stepper.on_ground}),
                );
                if retries >= 4 {
                    return Ok(DigResult::Unbreakable);
                }
                let (choice, expected) =
                    self.inv
                        .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water);
                if let Some(c) = choice {
                    self.select_slot_choice(tx_wire, c).await?;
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
                    hurried: false,
                    pos: target,
                    started_tick: self.tick_num,
                    expected_ticks: expected.max(1) + u64::from(retries) * 4,
                    last_swing_tick: self.tick_num,
                    stop_sent: false,
                    seq: self.block_seq,
                    retries,
                    had_falling_above: self.world.has_falling_above(bx, by, bz)
                        || registry::block_info(state).is_falling(),
                });
            } else if !pb.stop_sent && self.tick_num - pb.last_swing_tick >= 4 {
                tx_wire.send(SB_PUNCH, &[]).await?;
                pb.last_swing_tick = self.tick_num;
            }
        } else {
            let (choice, expected) =
                self.inv
                    .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water);
            if expected == u64::MAX {
                return Ok(DigResult::Unbreakable);
            }
            let held_before = self.held_slot;
            let swapped = matches!(choice, Some(SlotChoice::SwapFromInv { .. }));
            if let Some(c) = choice {
                self.select_slot_choice(tx_wire, c).await?;
            }
            // the server applies a newly held tool's efficiency at the player's next tick: a START sent
            // with the switch is no instant break there, and the block stayed until the 22-tick retry.
            // Finish it like a normal dig instead: STOP two ticks later.
            let switched = swapped || self.held_slot != held_before;
            let expected = if expected <= 1 && switched {
                2
            } else {
                expected
            };
            let hurried = self.hurried(target);
            let (at_once, full) = (expected <= 1, expected);
            let expected = if hurried && !at_once {
                let p = self
                    .inv
                    .best_progress_for(state, self.stepper.on_ground, self.stepper.in_water)
                    .1;
                hurried_ticks(p).max(u64::from(switched))
            } else {
                expected
            };
            self.block_seq += 1;
            if self.trace_clicks {
                crate::ledger::emit(
                    json!({"event":"dig_start","worker":self.name,"seq":self.block_seq,"target":target,
                    "expected":expected,"tick":self.tick_num}),
                );
            }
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
            if hurried && expected == 0 {
                self.block_seq += 1;
                let stop = encode_player_action(
                    PlayerActionKind::StopDestroyBlock,
                    bx,
                    by,
                    bz,
                    face,
                    self.block_seq,
                );
                tx_wire.send(SB_PLAYER_ACTION, &stop).await?;
            }
            if hurried && (at_once || expected == 0) {
                self.go_ahead(target, state, full);
                return Ok(DigResult::Breaking);
            }
            self.pending_break = Some(PendingBreak {
                hurried,
                pos: target,
                started_tick: self.tick_num,
                expected_ticks: expected,
                last_swing_tick: self.tick_num,
                // (an instant break needs no stop; a hurried dig of one tick does: without it every hasted dirt block
                // waited for the retry, and a 16x10x5 box took 17 minutes)
                stop_sent: at_once,
                seq: self.block_seq,
                retries: 0,
                had_falling_above: self.world.has_falling_above(bx, by, bz),
            });
        }
        Ok(DigResult::Breaking)
    }

    /// Gravel or sand has come down on the bot and it stands in it: that dug away first. Its pillar's cell counted as built
    /// (it is solid) and it waited 50 s to rise, then suffocated under the next one. True when it used the tick.
    async fn dig_free(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some(c) = buried_in(&self.world, self.pose.xyz) else {
            return Ok(false);
        };
        let r = self.drive_break(tx_wire, c).await?;
        if self.tick_num % 20 == 0 {
            crate::ledger::emit(
                json!({"event":"dig_free","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz,"result":format!("{r:?}")}),
            );
        }
        Ok(matches!(r, DigResult::Breaking | DigResult::Done))
    }

    /// Lava has run onto the bot: drop everything and step to the nearest cell clear of it. True while it burns.
    async fn leave_lava(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let [x, y, z] = self.pose.xyz;
        // (over the cell it jumped from it is not out yet: that is when the block goes under it)
        let from = self.grounded_block_pos();
        let hop = !self.stepper.on_ground
            && y < f64::from(from.1) + 1.4
            && self.world.is_lava(from.0, from.1, from.2);
        if !hop && !movement::in_lava(&self.world, x, y, z) {
            return Ok(false);
        }
        let lid = (from.0, from.1 + 2, from.2);
        if let Some(old) = self.pending_break.take_if(|b| b.pos != lid) {
            self.maybe_abort_break(tx_wire, old.pos).await?;
        }
        if self.lava_exit.is_none_or(|(_, t)| self.tick_num >= t) || !self.stepper.has_path() {
            // (from where it jumped: a block up in the jump, there was a way that it had no more once it landed)
            let here = from;
            let world = &self.world;
            let near_lava = |c: (i32, i32, i32)| {
                (-1..=1).any(|dx| {
                    (-1..=1).any(|dz| (0..=1).any(|dy| world.is_lava(c.0 + dx, c.1 + dy, c.2 + dz)))
                })
            };
            let path = movement::find_path(
                world,
                here,
                |x, y, z| (x, y, z) != here && !near_lava((x, y, z)),
                |_, _, _| 0,
                2000,
            );
            if self.tick_num % 10 == 0 || path.is_some() {
                crate::ledger::emit(
                    json!({"event":"leave_lava","worker":self.name,"pos":self.pose.xyz,"health":self.health,
                    "to":path.as_ref().and_then(|p| p.last()).map(|c| [c.0,c.1,c.2])}),
                );
            }
            let found = path.is_some();
            if let Some(p) = path {
                self.stepper.set_path(p);
                self.path_target = None;
            }
            if !found {
                self.plug_lava(tx_wire).await?;
                // (again at once, not after a second: it burns)
                self.lava_exit = None;
                return Ok(true);
            }
            self.lava_exit = Some((here, self.tick_num + 20));
        }
        Ok(true)
    }

    fn eye_cell(&self) -> (i32, i32, i32) {
        let p = self.pose.xyz;
        (
            p[0].floor() as i32,
            (p[1] + 1.62).floor() as i32,
            p[2].floor() as i32,
        )
    }

    /// The head in a block (gravel that came down, a block somebody placed): dig it out. True when it used the tick.
    async fn buried_guard(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let mut e = self.eye_cell();
        let f = self.pose.block_pos();
        if self.world.is_solid(f.0, f.1, f.2) && self.world.is_falling(f.0, f.1, f.2) {
            // (up to the knees in gravel no step leads out either)
            e = f;
        }
        if !self.world.is_solid(e.0, e.1, e.2) || self.world.is_kept(e.0, e.1, e.2) {
            return Ok(false);
        }
        Ok(matches!(
            self.drive_break(tx_wire, e).await?,
            DigResult::Breaking | DigResult::Done
        ))
    }

    /// No cell clear of the lava to walk to (at the bottom of a shaft it ran into): up on blocks placed under it, or with
    /// no room to jump the cells beside it blocked off. It called for a way out every tick and stood in the lava for good.
    async fn plug_lava(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let here = self.grounded_block_pos();
        let room = !self.world.is_solid(here.0, here.1 + 2, here.2);
        let beside =
            [(1, 0), (0, 1), (-1, 0), (0, -1)].map(|(dx, dz)| (here.0 + dx, here.1, here.2 + dz));
        let cell = if room {
            Some(here)
        } else {
            beside.into_iter().find(|c| {
                self.world.is_lava(c.0, c.1, c.2)
                    && self.world.find_place_support(c.0, c.1, c.2).is_some()
            })
        };
        let Some(c) = cell else {
            // walled in with a block over the head (its own bridge): that one away, for room to jump
            let _ = self
                .drive_break(tx_wire, (here.0, here.1 + 2, here.2))
                .await?;
            return Ok(());
        };
        let r = self.try_place_block(tx_wire, c, None).await?;
        if matches!(r, PlaceOutcome::Placed) {
            // (not in own_placed: taking it down would let the lava back)
            self.world.own_placed.remove(&c);
        }
        if self.tick_num % 20 == 0 || matches!(r, PlaceOutcome::Placed) {
            crate::ledger::emit(
                json!({"event":"plug_lava","worker":self.name,"cell":[c.0,c.1,c.2],"result":format!("{r:?}"),
                "pos":self.pose.xyz}),
            );
        }
        Ok(())
    }

    /// Under water: swim up, and short of air mine the block over the head. True when it used the tick.
    async fn drown_guard(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        if self.leave_lava(tx_wire).await? {
            return Ok(true);
        }
        if self.dig_free(tx_wire).await? {
            return Ok(true);
        }
        let feet = self.pose.block_pos();
        // A route that dives (under an ice sheet there is no other) is swum while the air lasts. Swimming up
        // at once, the bot bobbed over the first waypoint under water until the time ran out (terrain_nav).
        if self.air_supply < 140 {
            self.surfacing = true;
        } else if self.air_supply >= 240 {
            self.surfacing = false;
        }
        // Head under water: know the way to air, and turn back while the air lasts for it (about 10 ticks a block).
        // Straight up is rock in a flooded cave, and digging through it takes 25 times as long under water.
        if self.stepper.in_water && self.world.is_water(feet.0, feet.1 + 1, feet.2) {
            if self.tick_num % 10 == 0 && !self.surfacing {
                if let Some(way) = movement::path_to_air(&self.world, feet) {
                    if i64::from(self.air_supply) < way.len() as i64 * 10 + 60 {
                        self.surfacing = true;
                    }
                }
            }
            if self.surfacing {
                if !self.to_air || !self.stepper.has_path() {
                    self.to_air = false;
                    if let Some(way) =
                        movement::path_to_air(&self.world, feet).filter(|w| !w.is_empty())
                    {
                        if let Some(pb) = self.pending_break.take() {
                            self.maybe_abort_break(tx_wire, pb.pos).await?;
                        }
                        self.stepper.set_path(way);
                        self.path_target = None;
                        self.to_air = true;
                    }
                }
                if self.to_air {
                    self.stepper.swim_up = false;
                    return Ok(true);
                }
            }
        } else {
            self.to_air = false;
        }
        let diving = !self.surfacing
            && self
                .stepper
                .waypoints
                .front()
                .is_some_and(|w| self.world.is_water(w.0, w.1 + 1, w.2));
        if self.stepper.in_water
            && !diving
            && (self.air_supply < 240 || self.world.is_water(feet.0, feet.1 + 1, feet.2))
        {
            self.stepper.swim_up = true;
            if self.air_supply < 210 {
                let eye_lid = (feet.0, feet.1 + 1, feet.2);
                let head_lid = (feet.0, (self.pose.xyz[1] + 2.05).floor() as i32, feet.2);
                let blocker = if self.world.is_solid(eye_lid.0, eye_lid.1, eye_lid.2)
                    && !self.world.is_unbreakable(eye_lid.0, eye_lid.1, eye_lid.2)
                {
                    Some(eye_lid)
                } else if self.world.is_solid(head_lid.0, head_lid.1, head_lid.2)
                    && !self
                        .world
                        .is_unbreakable(head_lid.0, head_lid.1, head_lid.2)
                {
                    Some(head_lid)
                } else {
                    None
                };
                if let Some(bpos) = blocker {
                    let _ = self.drive_break(tx_wire, bpos).await?;
                    return Ok(true);
                }
            }
        } else {
            self.stepper.swim_up = false;
        }
        Ok(false)
    }

    async fn step_active_lease(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.survive(tx_wire).await? {
            return Ok(());
        }
        // no pickaxe, or no food while hungry: go to the base with the section held (the heartbeat keeps
        // its lease; handed back, each section used a retry, and a 16-bot run failed 429 sections that way
        // while the first leases taught the bots where the base is)
        if self.trip.is_none() && self.tick_num % 20 == 0 {
            if let Some(reason) = self.trip_reason(true) {
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                self.start_trip(reason);
            }
        }
        if self.trip.is_some() {
            self.step_trip(tx_wire).await?;
            if self.trip.is_none() {
                // back to the section: its watchdogs start over
                let now = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = now;
                    l.started_tick = now;
                    l.travel_best = (f64::MAX, now);
                }
            }
            return Ok(());
        }
        // at the base with its tools: the respawn point before the walk to the section
        if self.step_spawn_bed(tx_wire).await? || self.step_sleep(tx_wire).await? {
            self.act = Some("bed");
            // the section's watchdogs start over, as after a base trip: the time in bed or on the way to it
            // counted as no progress and the section went back as 'stuck 284 blocks away' (4 times in a
            // 2-bot trench run)
            let now = self.tick_num;
            if let Some(l) = &mut self.active_lease {
                l.progress_tick = now;
                l.started_tick = now;
                l.travel_best = (f64::MAX, now);
            }
            return Ok(());
        }
        for _ in 0..acts_a_tick() {
            if self.far_ahead() {
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = self.tick_num;
                }
                break;
            }
            self.acted_now = false;
            self.step_lease_work(tx_wire).await?;
            if !self.acted_now || self.active_lease.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Drown guard, eating and defence, for lease work and for a bot waiting for work. Returns true when
    /// it used the tick.
    async fn survive(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        // drowning: 6 bots drowned in the 64-bot trench where it crosses water (only suite steps had this)
        if self.drown_guard(tx_wire).await?
            || (self.active_suite.is_none() && self.buried_guard(tx_wire).await?)
        {
            self.act = Some("escape");
            return Ok(true);
        }
        // eating: lease work never ate, so health stopped coming back once food fell under 18 and night
        // mobs wore the bots down (23 deaths in the 64-bot trench, zombies, pillagers, spiders)
        if self.lease_eat_until > 0 {
            // (the server's word that the bite began may take seconds: at 5 server ticks a second bots let go
            // after 8 of their own ticks, over and over, and starved with bread in hand)
            let not_started = self.bite_refused(self.lease_eat_start);
            self.lease_eat_until = self.bite_until(self.lease_eat_until);
            if self.food > self.lease_eat_start
                || self.tick_num >= self.lease_eat_until
                || not_started
            {
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::ReleaseUseItem,
                            0,
                            0,
                            0,
                            Direction::Down,
                            self.block_seq,
                        ),
                    )
                    .await?;
                if not_started {
                    self.eat_fail = self.eat_fail.saturating_add(1);
                    self.held_slot = -1;
                } else if self.food > self.lease_eat_start {
                    self.eat_fail = 0;
                }
                self.lease_eat_cd = self.tick_num + if self.eat_fail >= 2 { 600 } else { 4 };
                if self.eat_fail >= 2 {
                    self.eat_fail = 0;
                }
                self.lease_eat_until = 0;
            } else {
                self.act = Some("eat");
                return Ok(true);
            }
        }
        // low on health under an archer it cannot hit: walk away from it (out of its range or sight), and from what is
        // slower than the bot. Once away it eats: 9 of 20 bots fought on among zombies to their last heart
        if self.health < 8.0 && self.active_suite.is_none() {
            let threat = self
                .hurt_by
                .filter(|(_, t)| self.tick_num < t + 100)
                .and_then(|(id, _)| self.entities.by_id.get(&id).cloned());
            if let Some(m) = threat {
                let (dx, dz) = (self.pose.xyz[0] - m.xyz[0], self.pose.xyz[2] - m.xyz[2]);
                let d = dx.hypot(dz).max(0.1);
                let slow = matches!(m.name, "zombie" | "husk" | "zombie_villager" | "drowned");
                let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
                let away = if slow {
                    self.entities.nearest_hostile(self.pose.xyz, 6.0).is_none()
                } else {
                    !clear_shot(&self.world, [m.xyz[0], m.xyz[1] + 1.5, m.xyz[2]], eye)
                };
                if (slow || d > 3.0)
                    && d < 20.0
                    && !(away && self.food < 20)
                    && self.tick_num >= self.stand_until
                {
                    if self.tick_num >= self.flee_until {
                        self.flee_until = self.tick_num + 100;
                        self.fight = None;
                        self.release_bow(tx_wire).await?;
                        crate::ledger::emit(
                            json!({"event":"flee","worker":self.name,"mob":m.name,"dist":d,"health":self.health}),
                        );
                    }
                    let away = (
                        (self.pose.xyz[0] + dx / d * 12.0).floor() as i32,
                        self.pose.xyz[1].floor() as i32,
                        (self.pose.xyz[2] + dz / d * 12.0).floor() as i32,
                    );
                    let goal = nearest_standable(&self.world, away);
                    if self.leads_into_cave(goal)
                        || !self.walk_toward_exact(goal) && !self.stepper.has_path()
                    {
                        // nowhere to go that way: stand and fight, for some seconds (looked at again on every tick it put
                        // the bow away on every tick, and the bot was shot ten times without an answer)
                        self.flee_until = 0;
                        self.stand_until = self.tick_num + 100;
                    } else {
                        self.act = Some("flee");
                        return Ok(true);
                    }
                }
            }
        }
        let hungry = self.food < 14 || (self.health < 16.0 && self.food < 20);
        let hurting = self.health < 10.0 && self.food < 20;
        // (between two suite cases it only waits: a bite begun there ran on into the next case, whose first item in
        // that slot the server then counted one down)
        if (hungry || hurting)
            && !self.suite_bot
            && self.tick_num >= self.lease_eat_cd
            && self
                .entities
                .nearest_hostile(self.pose.xyz, if hurting { 4.0 } else { 8.0 })
                .is_none()
            && self.start_eating(tx_wire).await?
        {
            self.act = Some("eat");
            return Ok(true);
        }
        // (a suite bot that had arrived ran at a drowned in the second before the server measured where it stands)
        if self.active_suite.is_none()
            && self.active_lease.is_none()
            && self.tick_num < self.suite_rest_until
        {
            return Ok(false);
        }
        // a zombie or pillager at night killed working bots: hit back what comes close. Archers shoot from
        // afar (7 of 64 trench bots were shot by a pillager patrol, more by skeletons on the trench rim): fight
        // the mob already fought, then the one that hurt the bot, then an archer that can see it
        let now = self.tick_num;
        self.mob_skip.retain(|_, until| *until > now);
        let me = self.pose.xyz;
        // where every bot of this Engine stands, for who shoots at an archer and for a clear line of fire
        let others: Vec<[f64; 3]> = match bot_positions().lock() {
            Ok(mut m) => {
                m.insert(self.name.clone(), me);
                m.iter()
                    .filter(|(n, _)| **n != self.name)
                    .map(|(_, p)| *p)
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        let eye = [me[0], me[1] + 1.62, me[2]];
        let d3 = |e: &TrackedEntity| {
            ((e.xyz[0] - me[0]).powi(2) + (e.xyz[1] - me[1]).powi(2) + (e.xyz[2] - me[2]).powi(2))
                .sqrt()
        };
        let skip = &self.mob_skip;
        // (no dive after a drowned with a trident: seven bots died that way in one lake, they swim on)
        let swims = self.stepper.in_water;
        // (an enderman does nothing to who leaves it alone)
        let hurt_by = self
            .hurt_by
            .filter(|(_, t)| now < t + 300)
            .map(|(id, _)| id);
        // (one given up on that has come after all: a zombie the bot had not got at for 5 s beat it to death at work)
        let here = |e: &TrackedEntity| {
            d3(e) <= 2.5
                || self
                    .hurt_by
                    .is_some_and(|(id, t)| id == e.id && now < t + 60)
        };
        let fightable = |e: &&TrackedEntity| {
            // (a zombie's horse does nothing either: its rider does)
            e.is_hostile
                && !matches!(e.name, "creeper" | "zombie_horse" | "skeleton_horse")
                && (e.name != "enderman" || hurt_by == Some(e.id))
                && (!skip.contains_key(&e.id) || here(e))
                && !(swims && e.xyz[1] < me[1] - 3.0 && d3(e) > 4.0)
        };
        // (of all in reach: with a creeper or one to skip nearest, the zombie behind it hit the bot unanswered)
        let near = self
            .entities
            .hostiles_near(me, 4.0)
            .into_iter()
            .filter(fightable)
            // (the one at hand to its end: in a crowd the nearest was another one every few ticks, and none ever fell)
            .min_by(|a, b| {
                let d = |e: &TrackedEntity| {
                    if self.fight.is_some_and(|f| f.0 == e.id) && d3(e) <= 3.0 {
                        -1.0
                    } else {
                        d3(e)
                    }
                };
                d(a).total_cmp(&d(b))
            })
            .cloned();
        let current = || {
            self.fight
                .and_then(|(id, ..)| self.entities.by_id.get(&id))
                .filter(fightable)
                .filter(|e| d3(e) <= 32.0)
                .cloned()
        };
        let attacker = || {
            self.hurt_by
                .filter(|(_, t)| now < t + 300)
                .and_then(|(id, _)| self.entities.by_id.get(&id))
                .filter(fightable)
                .filter(|e| d3(e) <= 32.0)
                .cloned()
        };
        let archer = || {
            self.entities
                .by_id
                .values()
                .filter(fightable)
                // (a witch first: one that was left alone threw from 10 blocks off, and 11 of 32 bots that died in the
                // tunnel cases were down to a few hearts from her poison)
                .filter(|e| {
                    matches!(
                        e.name,
                        "pillager" | "skeleton" | "stray" | "bogged" | "witch"
                    )
                })
                .map(|e| ((e.xyz[0] - me[0]).hypot(e.xyz[2] - me[2]), e))
                .filter(|(d, e)| {
                    *d <= 16.0
                        && (e.xyz[1] - me[1]).abs() <= 8.0
                        // the two nearest bots take it on: all 16 shooting at one skeleton spent a third
                        // of their time drawing bows
                        && others
                            .iter()
                            .filter(|p| (p[0] - e.xyz[0]).hypot(p[2] - e.xyz[2]) < *d)
                            .count()
                            < 2
                        && clear_shot(&self.world, [e.xyz[0], e.xyz[1] + 1.5, e.xyz[2]], eye)
                })
                .min_by(|a, b| {
                    (a.1.name != "witch")
                        .cmp(&(b.1.name != "witch"))
                        .then(a.0.total_cmp(&b.0))
                })
                .map(|(_, e)| e.clone())
        };
        // a creeper first, whatever else is there: 10 of 14 deaths at night were blasts, with the bot at another mob
        // (three hits with a step back after each: its fuse takes 1.5 s and stops when the bot is away)
        // (and one at hand until it is well away: at 5 blocks the bot turned to the next mob and back twice a second, and
        // the creeper went off 3 blocks behind it: 7 of 9 blasts)
        let at_one = self
            .fight
            .and_then(|f| self.entities.by_id.get(&f.0))
            .is_some_and(|e| e.name == "creeper")
            || now < self.creeper_until;
        let creeper = self
            .entities
            .hostiles_near(me, if at_one { 8.0 } else { 5.0 })
            .into_iter()
            // (close by also behind a corner: there it was not seen, and went off 1 block away while the bot hit a zombie)
            .filter(|e| {
                let by = d3(e) <= 3.5 && (e.xyz[1] - me[1]).abs() < 2.0;
                e.name == "creeper"
                    && (by || clear_shot(&self.world, [e.xyz[0], e.xyz[1] + 1.0, e.xyz[2]], eye))
            })
            .min_by(|a, b| d3(a).total_cmp(&d3(b)))
            .cloned();
        let bang = creeper.clone();
        let witch = || {
            let at_one = current().filter(|e| e.name == "witch");
            at_one.or_else(|| archer().filter(|e| e.name == "witch"))
        };
        let pick = creeper
            .or(near)
            .or_else(witch)
            .or_else(current)
            .or_else(attacker)
            .or_else(archer);
        // a blast 3 blocks off takes about 13 health in iron: with less, away from it (it is slower), for 10 s at most
        if let Some(c) = bang.filter(|_| self.health < 15.0 && self.active_suite.is_none()) {
            if now >= self.creeper_until + 200 {
                self.creeper_until = now + 200;
            }
            let (dx, dz) = (me[0] - c.xyz[0], me[2] - c.xyz[2]);
            let d = dx.hypot(dz).max(0.1);
            let to = (
                (me[0] + dx / d * 8.0).floor() as i32,
                me[1].floor() as i32,
                (me[2] + dz / d * 8.0).floor() as i32,
            );
            let goal = nearest_standable(&self.world, to);
            if now < self.creeper_until && !self.leads_into_cave(goal) {
                self.release_bow(tx_wire).await?;
                if self.walk_toward_exact(goal) || self.stepper.has_path() {
                    self.fight = None;
                    self.act = Some("flee");
                    return Ok(true);
                }
            }
        }
        if let Some(mob) = pick {
            self.act = Some("fight");
            self.step_defend_mob(tx_wire, mob).await?;
            return Ok(true);
        }
        self.fight = None;
        // out from under a roof before anything else: the next step to a chest or a bed led back under it
        if self.climb_out.is_some() {
            let here = self.grounded_block_pos();
            if self
                .step_climb_out(tx_wire, here, [here.0, here.1, here.2])
                .await?
            {
                self.act = Some("walk");
                if let Some(t) = self.trip.as_mut().filter(|t| t.chest_since > 0) {
                    t.chest_since += 1;
                }
                return Ok(true);
            }
        }
        self.release_bow(tx_wire).await?;
        Ok(false)
    }

    /// Hands the lease back with this outcome and asks for the next one in the same message.
    async fn report_lease(
        &mut self,
        tx_wire: &mut WireWriter,
        lease: ActiveLease,
        outcome: String,
        reason: String,
    ) -> Result<()> {
        self.world.roof = None;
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
        Ok(())
    }

    /// Lease clear with the picked target out of reach: walk to the nearest spot with any clear target in
    /// reach instead of chasing that one block. True while such a walk is under way.
    fn step_reach_walk(&mut self, target: (i32, i32, i32)) -> bool {
        if self.tick_num < self.reach_walk_until {
            if self.stepper.has_path() {
                return true;
            }
            // arrived (or the path was dropped): pick from here
            self.reach_walk_until = 0;
            // (in a tunnel look again at once: in those 10 ticks the walk to the pick's own block had taken the bot 40
            // blocks out of the far end, and this search called it back)
            if self
                .active_lease
                .as_ref()
                .is_none_or(|l| l.tunnel.is_none())
            {
                self.reach_search_after = self.tick_num + 10;
                return false;
            }
        }
        let feet = self.pose.block_pos();
        if self
            .reach_pillar
            .is_some_and(|(x, z, t)| t == target && x == feet.0 && z == feet.2)
        {
            // climbing at the spot: no new search until the climb ends
            return false;
        }
        let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
        if dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) <= 4.5
            || self.pending_break.is_some()
            || self.tick_num < self.reach_search_after
            || self.tick_num < self.pillar_jump_until + 20
            || !self.stepper.on_ground
        {
            return false;
        }
        let now_millis = now_ms();
        let cands = {
            let lease = self.active_lease.as_ref().unwrap();
            clear_candidates(
                &self.world,
                &lease.boxes,
                &[],
                Some((
                    &lease.assignment,
                    &self.work_world,
                    &lease.chunk_key,
                    lease.lease_epoch,
                    now_millis,
                    &self.lock_boxes,
                )),
                &lease.skipped,
                false,
            )
        };
        // its own pillar and steps last: from the first block of a pillar the nearest thing to mine was that block, so it
        // stepped off, mined it and began again, under every block left hanging over the pit
        let cands = without_own(cands, &self.world.own_placed);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        // (the layer being dug first)
        let layer = if self.tick_num >= self.layers_off_until {
            layer_floor(&cands, feet)
        } else {
            i32::MIN
        };
        let upper: Vec<_> = cands.iter().copied().filter(|c| c.1 >= layer).collect();
        let flat = find_reach_spot_path(&self.world, start, &upper, 3000, 0).or_else(|| {
            (upper.len() < cands.len())
                .then(|| find_reach_spot_path(&self.world, start, &cands, 3000, 0))
                .flatten()
        });
        if let Some((p, c)) = &flat {
            if p.is_empty() {
                // in reach of a candidate already: that one next (the pick's own may be out of reach)
                self.reach_goal = Some(*c);
                // (in a tunnel at once: the walk to the pick's own led out at the far end, over the hill and through a
                // cave to its other side, and on the way there this search called the bot back, for ten minutes)
                let l = self.active_lease.as_ref().unwrap();
                if l.tunnel.is_some()
                    && *c != target
                    && !l.skipped.contains(c)
                    && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                {
                    self.chase = None;
                    self.stepper.clear_path();
                    self.path_target = None;
                    return true;
                }
            }
        }
        // standing in reach of a candidate already (the pick prefers another): no pillar walk either,
        // two bots walked back and forth between two cells for the rest of a 64-bot run
        let here_ok = flat.as_ref().is_some_and(|(p, _)| p.is_empty());
        let flat = flat.filter(|(p, _)| !p.is_empty());
        let pillar_walk = flat.is_none();
        let found = flat.or_else(|| {
            if !here_ok && self.inv.has_placeable_block(None) {
                find_reach_spot_path(&self.world, start, &cands, 3000, 12)
            } else {
                None
            }
        });
        // the goal of a pillar search: climb there at once (the chase's pillar waited out a 5 s stall
        // before every block, a block up counted as progress, and 7 blocks ran past the 60 s skip; two
        // 64-bot trench bots skipped a grass block 12 over the floor round after round)
        // the walk's goal block is the next target: the pick's own was out of reach, and pillaring toward
        // it while the reach search walked to another block's spot ended in a climb-and-ride-down loop
        // under floating blocks (16-bot trench, 1100 pillar_down events for one bot)
        if let Some((_, c)) = &found {
            self.reach_goal = Some(*c);
        }
        let goal_t = found.as_ref().map_or(target, |(_, c)| *c);
        self.reach_pillar = match (&found, pillar_walk) {
            // an empty path: the pillar spot is the cell the bot stands in
            (Some((p, _)), true) => Some(
                p.last()
                    .map_or((start.0, start.2, goal_t), |c| (c.0, c.2, goal_t)),
            ),
            _ => None,
        };
        if self
            .reach_pillar
            .is_some_and(|(x, z, _)| (x, z) != (start.0, start.2))
            || self.reach_pillar.is_none()
        {
            self.reach_pillar_rise = (i32::MIN, self.tick_num);
        }
        match found.map(|(p, _)| p) {
            Some(p) if !p.is_empty() => {
                // there twice and nothing dug since: the chase goes for the target instead (the walk to a block by a
                // pool and the way round to the target took turns until the job timed out)
                let to = p.last().copied().unwrap_or(start);
                let progress = self.active_lease.as_ref().map_or(0, |l| l.progress_tick);
                let again = if (self.reach_again.0, self.reach_again.1) == (to, progress) {
                    self.reach_again.2 + 1
                } else {
                    0
                };
                self.reach_again = (to, progress, again);
                if again >= 2 {
                    crate::ledger::emit(
                        json!({"event":"reach_again","worker":self.name,"pos":self.pose.xyz,"to":[to.0,to.1,to.2],
                        "goal":[goal_t.0,goal_t.1,goal_t.2],"target":[target.0,target.1,target.2],
                        "below":self.world.block_name(goal_t.0, goal_t.1 - 1, goal_t.2)}),
                    );
                    self.reach_again.2 = 0;
                    self.reach_goal = None;
                    // (kept: its way round led past a nearer block, that one's way back past this one, and the bot paced
                    // between the two for 200 s)
                    self.hold_target = Some((target, self.tick_num + 600));
                    self.reach_search_after = self.tick_num + 600;
                    return false;
                }
                let n = p.len() as u64;
                if self.tick_num % 20 == 0 {
                    crate::ledger::emit(
                        json!({"event":"reach_walk","worker":self.name,"target":[target.0,target.1,target.2],
                            "to":p.last().map(|c| [c.0,c.1,c.2]),"len":n,
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                    );
                }
                self.stepper.set_path(p);
                self.path_target = None;
                self.chase = None;
                self.reach_walk_until = self.tick_num + 40 + n * 12;
                true
            }
            _ => {
                // nothing in reach of any walkable spot: the chase's fallbacks (dig, pillar) for a while
                self.reach_search_after = self.tick_num + 100;
                let feet = self.pose.block_pos();
                // (not with the target above: a bot climbing out of a water shaft under the trench rode
                // its pillar back into the water at the top, again and again)
                self.reach_on_own_pillar = !here_ok
                    && target.1 <= feet.1 + 1
                    && self.stepper.on_ground
                    && self.pillar_cells.contains(&(feet.0, feet.1 - 1, feet.2))
                    && self.world.is_solid(feet.0, feet.1 - 1, feet.2);
                if self.reach_on_own_pillar {
                    // one block down: look again from there at once
                    self.reach_search_after = self.tick_num + 10;
                }
                false
            }
        }
    }

    /// Waiting for work in a cell another bot wants to build in: walk off. (A finished bot stood in its neighbour's
    /// wall, the server refused the blocks and the section failed.)
    fn make_room(&mut self) {
        let me = self.pose.xyz;
        if let Ok(mut m) = bot_positions().lock() {
            m.insert(self.name.clone(), me);
        }
        if self.stepper.has_path() || self.tick_num % 5 != 0 {
            return;
        }
        let wanted: Vec<(i32, i32, i32)> = {
            let Ok(mut m) = wanted_cells().lock() else {
                return;
            };
            let now = Instant::now();
            m.retain(|_, until| *until > now);
            m.keys().copied().collect()
        };
        if !wanted.iter().any(|c| stands_in(me, *c)) {
            return;
        }
        let f = self.pose.block_pos();
        let free = |x: i32, y: i32, z: i32| {
            (x - f.0).abs() + (z - f.2).abs() >= 3
                && !wanted
                    .iter()
                    .any(|c| stands_in([f64::from(x) + 0.5, f64::from(y), f64::from(z) + 0.5], *c))
        };
        let path = movement::find_path(
            &self.world,
            nearest_standable(&self.world, f),
            free,
            |_, _, _| 0,
            3000,
        );
        if let Some(p) = path.filter(|p| p.last().is_some_and(|c| free(c.0, c.1, c.2))) {
            crate::ledger::emit(
                json!({"event":"make_room","worker":self.name,"pos":me,"to":p.last()}),
            );
            self.stepper.set_path(p);
            self.path_target = None;
        } else if self.stepper.on_ground {
            // no room to walk off: up along with the other one, block by block
            self.stepper.trigger_jump();
        }
    }

    /// Leaves a block of the section alone for 10 s.
    fn spare(&mut self, c: (i32, i32, i32)) {
        let until = self.tick_num + 200;
        if let Some(l) = &mut self.active_lease {
            l.skipped.insert(c);
            // (two minutes with nothing dug: given up like any other, the server's audit opens the section again)
            if self.tick_num < l.started_tick.max(l.progress_tick) + 2400 {
                l.spared.insert(c, until);
            }
        }
        self.reach_goal = None;
        self.chase = None;
    }

    /// Where this Engine's other bots are that have their body in the cell.
    fn bots_in(&self, cell: (i32, i32, i32)) -> Vec<[f64; 3]> {
        bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, p)| **n != self.name && stands_in(**p, cell))
                .map(|(_, p)| *p)
                .collect()
        })
    }

    /// Another block of the section in reach that can be dug from here.
    fn other_in_reach(&self, not: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let l = self.active_lease.as_ref()?;
        let (f, p) = (self.pose.block_pos(), self.pose.xyz);
        let mut best: Option<(f64, (i32, i32, i32))> = None;
        for y in f.1 - 4..=f.1 + 6 {
            for z in f.2 - 5..=f.2 + 5 {
                for x in f.0 - 5..=f.0 + 5 {
                    let d = dist_to_block(p[0], p[1] + 1.62, p[2], x, y, z);
                    if (x, y, z) != not
                        && d <= 4.3
                        && best.is_none_or(|b| d < b.0)
                        && self.world.is_solid(x, y, z)
                        && in_any_box(&l.boxes, x, y, z)
                        && !l.skipped.contains(&(x, y, z))
                        && !self.world.touches_fluid_side_or_top(x, y, z)
                        && !self.world.is_unbreakable(x, y, z)
                        && !self.world.is_protected(x, y, z)
                    {
                        best = Some((d, (x, y, z)));
                    }
                }
            }
        }
        best.map(|b| b.1)
    }

    /// Another bot stands on this block and would not get over the fall.
    fn drops_a_bot(&self, c: (i32, i32, i32)) -> bool {
        let on = (c.0, c.1 + 1, c.2);
        let bots: Vec<(String, [f64; 3])> = bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, p)| **n != self.name && stands_in(**p, on))
                .map(|(n, p)| (n.clone(), *p))
                .collect()
        });
        bots.iter().any(|(n, p)| {
            let health = bot_health()
                .lock()
                .ok()
                .and_then(|m| m.get(n).copied())
                .unwrap_or(20.0);
            would_fall(&self.world, *p, c, health)
        })
    }

    /// Another bot of this Engine stands in the cell: asks it to move off.
    fn cell_taken(&self, cell: (i32, i32, i32)) -> bool {
        let taken = bot_positions().lock().is_ok_and(|m| {
            m.iter()
                .any(|(n, p)| *n != self.name && stands_in(*p, cell))
        });
        if taken {
            if let Ok(mut m) = wanted_cells().lock() {
                m.insert(cell, Instant::now() + Duration::from_secs(3));
            }
        }
        taken
    }

    /// Record this bot's position; with 10 or more of this Engine's bots in its spot, step to a free
    /// neighbouring cell (the one with the fewest bots). True while stepping aside.
    fn step_uncrowd(&mut self) -> bool {
        let me = self.pose.xyz;
        let (crowd, near): (usize, Vec<[f64; 3]>) = {
            let Ok(mut m) = bot_positions().lock() else {
                return false;
            };
            m.insert(self.name.clone(), me);
            if self.tick_num % 5 != 0 || self.tick_num < self.uncrowd_until {
                return self.tick_num < self.uncrowd_until && self.stepper.has_path();
            }
            let near: Vec<[f64; 3]> = m
                .iter()
                .filter(|(n, p)| {
                    **n != self.name
                        && (p[0] - me[0]).abs() < 3.0
                        && (p[2] - me[2]).abs() < 3.0
                        && (p[1] - me[1]).abs() < 2.5
                })
                .map(|(_, p)| *p)
                .collect();
            let crowd = near
                .iter()
                .filter(|p| {
                    (p[0] - me[0]).abs() < 0.7
                        && (p[2] - me[2]).abs() < 0.7
                        && (p[1] - me[1]).abs() < 1.0
                })
                .count();
            (crowd, near)
        };
        if crowd < 9 || self.pending_break.is_some() {
            return false;
        }
        let feet = self.pose.block_pos();
        let mut best: Option<((i32, i32, i32), usize)> = None;
        for (dx, dz) in [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ] {
            for dy in [0, 1, -1] {
                let c = (feet.0 + dx, feet.1 + dy, feet.2 + dz);
                if !movement::is_standable_dry(&self.world, c.0, c.1, c.2) {
                    continue;
                }
                let n = near
                    .iter()
                    .filter(|p| p[0].floor() as i32 == c.0 && p[2].floor() as i32 == c.2)
                    .count();
                if best.is_none_or(|b| n < b.1) {
                    best = Some((c, n));
                }
                break;
            }
        }
        let Some((cell, _)) = best else {
            return false;
        };
        // it did not get there twice (a step up round a corner): work on instead of trying for the rest of the job
        self.uncrowd_from = if self.uncrowd_from.0 == feet {
            (feet, self.uncrowd_from.1 + 1)
        } else {
            (feet, 1)
        };
        if self.uncrowd_from.1 > 2 {
            return false;
        }
        crate::ledger::emit(
            json!({"event":"uncrowd","worker":self.name,"crowd":crowd,"to":[cell.0,cell.1,cell.2],
                "pos":[me[0],me[1],me[2]]}),
        );
        self.stepper.set_path(vec![cell]);
        self.path_target = None;
        self.uncrowd_until = self.tick_num + 30;
        true
    }

    /// One tick of plugging the fluid in and beside the lease's boxes. False when nothing is left to plug.
    async fn step_lease_plug(&mut self, tx_wire: &mut WireWriter, near_only: bool) -> Result<bool> {
        if self.in_wet_opening() {
            return Ok(false);
        }
        let (cell, since) = {
            let lease = self.active_lease.as_ref().unwrap();
            let stick = lease.plug_chase.map(|c| c.0);
            let Some(cell) = pick_lease_plug_cell(
                &self.world,
                &lease.boxes,
                &lease.plug_given_up,
                &self.pose,
                stick,
                near_only,
                lease.tunnel.is_none() && lease.plugged_out.len() < 96,
            ) else {
                self.active_lease.as_mut().unwrap().plug_chase = None;
                return Ok(false);
            };
            let since = match lease.plug_chase {
                Some((c, t)) if c == cell => t,
                _ => self.tick_num,
            };
            (cell, since)
        };
        self.active_lease.as_mut().unwrap().plug_chase = Some((cell, since));
        let boxes = &self.active_lease.as_ref().unwrap().boxes;
        let outside = !near_boxes(boxes, cell, 1);
        // out there nothing is dug, not on the way either: up out of the pit on a pillar
        self.world.plug_only = outside.then(|| boxes.clone());
        let give_up = |w: &mut Self, why: &str| {
            crate::ledger::emit(
                json!({"event":"plug_give_up","worker":w.name,"cell":[cell.0,cell.1,cell.2],"why":why,
                    "block":w.world.block_name(cell.0,cell.1,cell.2),
                    "pos":[w.pose.xyz[0],w.pose.xyz[1],w.pose.xyz[2]]}),
            );
            let l = w.active_lease.as_mut().unwrap();
            l.plug_given_up.insert(cell);
            l.plug_chase = None;
        };
        // 60 s on one cell: a cell the bot cannot get near does not hold the section for ever
        if self.tick_num > since + 1200 {
            give_up(self, "timeout");
            return Ok(true);
        }
        // (of cobblestone in a tunnel: a door in it is told by that)
        let kind = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .map(|_| "cobblestone");
        let placed = self.try_place_block(tx_wire, cell, kind).await?;
        let waited = self.tick_num - since;
        if waited > 0 && waited % 100 == 0 {
            crate::ledger::emit(
                json!({"event":"plug_wait","worker":self.name,"cell":[cell.0,cell.1,cell.2],"result":format!("{placed:?}"),
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
            );
        }
        match placed {
            PlaceOutcome::Placed => {
                // (not in own_placed: the end-of-section teardown would open a plug outside the boxes again)
                self.world.own_placed.remove(&cell);
                let now = self.tick_num;
                let l = self.active_lease.as_mut().unwrap();
                if outside && l.plugged_out.insert(cell) {
                    crate::ledger::emit(
                        json!({"event":"plug_out","worker":self.name,"cell":[cell.0,cell.1,cell.2],"n":l.plugged_out.len()}),
                    );
                }
                if near_only {
                    l.plug_chase = None;
                }
                l.progress_tick = now;
                self.settle_until_tick = self.tick_num + 4;
                if self.tick_num % 20 == 0 {
                    crate::ledger::emit(
                        json!({"event":"plug_work","worker":self.name,"cell":[cell.0,cell.1,cell.2],
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                    );
                }
            }
            PlaceOutcome::TooFar | PlaceOutcome::NoBlocks if near_only => {
                self.active_lease.as_mut().unwrap().plug_chase = None;
                return Ok(false);
            }
            // (water over a tunnel's roof: up to it on a pillar)
            PlaceOutcome::TooFar
                if self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.tunnel.is_some()) =>
            {
                if self.chase_out_of_reach(tx_wire, cell).await? {
                    give_up(self, "out of reach");
                }
            }
            PlaceOutcome::TooFar => {
                // (no walk leads to a cell 10 up the wall: bots stood under the lake beside S1 Airport's pit, a minute a cell)
                let sup = self
                    .world
                    .find_place_support(cell.0, cell.1, cell.2)
                    .map_or(cell, |s| s.0);
                // on foot while there is a way (20 s at most), then along a planned one, and with none of these up to it
                let climbing = self.stepper.has_path() && self.path_target.is_none();
                let walks =
                    !self.dry.on_the_way() && !climbing && waited <= 400 && self.walk_toward(cell);
                let stands = self.dry.on_the_way() || !self.stepper.has_path();
                if !walks && stands && self.step_work_way(tx_wire, sup).await? {
                    // every step of a long climb counts
                    let l = self.active_lease.as_mut().unwrap();
                    l.plug_chase = Some((cell, since.max(self.tick_num.saturating_sub(900))));
                } else if !walks
                    && (waited > 100
                        || waited > 20
                            && self.tick_num < self.plug_far_until
                            && !self.stepper.has_path())
                {
                    // (the next cell at once: 5 s of waiting for each cell of a pool with no way to it)
                    self.plug_far_until = self.tick_num + 200;
                    // no way there on foot (water left hanging over the pit): up to it, as to a block out of reach
                    // afloat over it, too deep to reach: the water right under the feet first, the rest from on top of that
                    let p = self.pose.block_pos();
                    if self.stepper.in_water || self.world.is_water(p.0, p.1 - 1, p.2) {
                        let given_up = &self.active_lease.as_ref().unwrap().plug_given_up;
                        let under =
                            (cell.1 + 1..p.1)
                                .rev()
                                .take(3)
                                .map(|y| (p.0, y, p.2))
                                .find(|c| {
                                    self.world.is_water(c.0, c.1, c.2)
                                        && !given_up.contains(c)
                                        && self.world.find_place_support(c.0, c.1, c.2).is_some()
                                });
                        if let Some(c) = under.filter(|_| (p.0, p.2) == (cell.0, cell.2)) {
                            let now = self.tick_num;
                            self.active_lease.as_mut().unwrap().plug_chase = Some((c, now));
                            return Ok(true);
                        }
                    }
                    self.expire_fallback_path();
                    if !(self.stepper.has_path() && self.path_target.is_none()) {
                        self.stepper.clear_path();
                        self.path_target = None;
                        let p = self.pose.block_pos();
                        let near = (p.0 - cell.0).abs().max((p.2 - cell.2).abs()) <= 4;
                        self.unstick_toward(tx_wire, [cell.0, cell.1, cell.2], near, true)
                            .await?;
                    }
                }
            }
            PlaceOutcome::NeedJumpWait if waited > 60 && !self.stepper.has_path() => {
                // it stands in the cell and cannot jump clear of it: a step aside, from the water also up onto the bank
                let p = self.pose.block_pos();
                let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
                let solid = |c: (i32, i32, i32)| self.world.is_solid(c.0, c.1, c.2);
                let lid = (p.0, p.1 + 2, p.2);
                let up = if self.stepper.in_water && !solid(lid) {
                    2
                } else {
                    0
                };
                let aside = (0..=up)
                    .flat_map(|dy| sides.map(|(dx, dz)| (p.0 + dx, p.1 + dy, p.2 + dz)))
                    .find(|&(x, y, z)| {
                        solid((x, y - 1, z))
                            && !solid((x, y, z))
                            && !solid((x, y + 1, z))
                            && !self.world.is_lava(x, y, z)
                    });
                if let Some(c) = aside {
                    self.stepper.set_path(vec![c]);
                    self.path_target = None;
                } else {
                    // walled in: the block over its head, for room to jump, or afloat with that open a step in the wall
                    let wall = sides
                        .iter()
                        .flat_map(|(dx, dz)| [1, 2].map(|dy| (p.0 + dx, p.1 + dy, p.2 + dz)))
                        .find(|&c| {
                            solid(c)
                                && !self.world.is_unbreakable(c.0, c.1, c.2)
                                && self.boxed_in(c)
                        });
                    let dig = if solid(lid) || !self.stepper.in_water {
                        Some(lid)
                    } else {
                        wall
                    };
                    let shut = match dig {
                        Some(c) => matches!(self.drive_break(tx_wire, c).await?, DigResult::Wet),
                        None => true,
                    };
                    if shut {
                        // that one stays (water behind it): out of here the way there is, and back from the other side
                        let out = |x: i32, y: i32, z: i32| {
                            (x - p.0).abs() + (z - p.2).abs() > 2 && !self.world.is_fluid(x, y, z)
                        };
                        if let Some(way) =
                            movement::find_path(&self.world, p, out, |_, _, _| 0, 400)
                        {
                            self.stepper.set_path(way);
                            self.path_target = None;
                        }
                    }
                }
            }
            PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
            PlaceOutcome::NoSupport => give_up(self, "no support"),
            // out of blocks: wait (drops, a top-up); the 60 s timeout still ends the wait for this cell
            PlaceOutcome::NoBlocks => {}
            PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
        }
        Ok(true)
    }

    /// One tick of the way to a far section; hands it back after 3 minutes without getting closer.
    async fn step_travel(
        &mut self,
        tx_wire: &mut WireWriter,
        center: (i32, i32, i32),
    ) -> Result<()> {
        // (in the pit the job digs, the next section is across its floor or down its wall, not out of it and in again)
        let clear = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_AREA");
        if self.step_on_work_way(tx_wire).await? {
            let now = self.tick_num;
            let l = self.active_lease.as_mut().unwrap();
            l.progress_tick = now;
            l.travel_best.1 = now;
            return Ok(());
        }
        if (!clear || self.dry.leaving()) && self.step_way_out(tx_wire).await? {
            return Ok(());
        }
        // no closer for 5 s (no way out of the pit the job dug: the walls are higher than a step):
        // goto's fallbacks, carve steps or pillar, toward the lease. The 64-bot trench ended with
        // dozens of bots standing in the pit with no path to their next lease.
        let d = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
            .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2]);
        // 3 minutes without getting 8 closer: hand the section back for a bot that can get there (a
        // 64-bot trench bot sat in a stone pit 196 off for the rest of the run, holding the last lease)
        let gave_up = {
            let now = self.tick_num;
            let l = self.active_lease.as_mut().unwrap();
            // (travel has its own watchdog: the work's 5-minute count starts when work does)
            l.progress_tick = now;
            if d < l.travel_best.0 - 8.0 {
                l.travel_best = (d, now);
            }
            now > l.travel_best.1 + 3600
        };
        if gave_up {
            crate::ledger::emit(
                json!({"event":"lease_unreached","worker":self.name,"dist":d,
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
            );
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            let lease = self.active_lease.take().unwrap();
            self.chase = None;
            self.report_lease(
                tx_wire,
                lease,
                "DEFERRED".to_owned(),
                format!("could not reach the chunk: stuck {d:.0} blocks away"),
            )
            .await?;
            return Ok(());
        }
        let stalled = self.stall_ticks((center.0, center.1 + 8192, center.2), d);
        self.expire_fallback_path();
        if clear
            && stalled > 60
            && d < 130.0
            && (self.step_work_way(tx_wire, center).await? || self.step_way_out(tx_wire).await?)
        {
            return Ok(());
        }
        let reached = if stalled > self.climb_wait() && !self.keeps_its_way(center, stalled) {
            self.climb_until = self.tick_num + 60;
            if !(self.stepper.has_path() && self.path_target.is_none()) {
                self.stepper.clear_path();
                self.path_target = None;
                // a pillar only for a lease centre about overhead: 470 blocks off, bots in a village house
                // tried to pillar on stairs and trapdoors ('pillar TooFar') for the rest of the run
                let near = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
                    .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2])
                    <= 6.0;
                self.unstick_toward(tx_wire, [center.0, center.1, center.2], near, false)
                    .await?;
            }
            if stalled > 400 {
                // try the planner again from wherever the fallbacks got us
                self.chase = None;
            }
            false
        } else {
            self.walk_toward(center)
        };
        if self.tick_num % 40 == 0 {
            let (bx, by, bz) = self.pose.block_pos();
            let mut around = Vec::new();
            for dy in 0..=2 {
                for dz in -1..=1 {
                    for dx in -1..=1 {
                        if self.world.is_solid(bx + dx, by + dy, bz + dz) {
                            around.push(format!(
                                "{},{},{}:{}",
                                bx + dx,
                                by + dy,
                                bz + dz,
                                self.world
                                    .block_name(bx + dx, by + dy, bz + dz)
                                    .unwrap_or("?")
                            ));
                        }
                    }
                }
            }
            crate::ledger::emit(
                json!({"event":"lease_travel","worker":self.name,"target":[center.0,center.1,center.2],
                    "pos":[self.pose.xyz[0].round(),self.pose.xyz[1].round(),self.pose.xyz[2].round()],
                    "reached":reached,"stride":self.stepper.stride,"careful":self.stepper.careful,"short":self.stepper.short,"vy":self.stepper.vy,"teleports":self.teleports,"food":self.food,"lead":self.lead.blocks(),
                    "fight":self.fight.map(|f| f.0),"has_path":self.stepper.has_path(),"pending_break":self.pending_break.is_some(),
                    "next":self.stepper.waypoints.iter().take(3).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                    "y":self.pose.xyz[1],"ground":self.stepper.on_ground,"water":self.stepper.in_water,
                    "x":self.pose.xyz[0],"z":self.pose.xyz[2],
                    "chunks":self.world.chunks.len(),"batches":self.chunk_batches,
                    "own_chunk":self.world.chunks.contains_key(&(bx >> 4, bz >> 4)),
                    "next_chunk":self.stepper.waypoints.front().map(|w| self.world.chunks.contains_key(&(w.0 >> 4, w.2 >> 4))),
                    "missing_box_chunks":self.active_lease.as_ref().map(|l| l.boxes.iter().flat_map(|b| {
                        let mut v = Vec::new();
                        for cz in (b.z >> 4)..=(b.south >> 4) { for cx in (b.x >> 4)..=(b.east >> 4) {
                            if !self.world.chunks.contains_key(&(cx, cz)) { v.push([cx, cz]); } } }
                        v }).collect::<Vec<_>>()),
                    "around":around}),
            );
        }
        if !reached && !self.stepper.has_path() && self.tick_num >= self.repath_cooldown_until {
            let near = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
                .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2])
                <= 6.0;
            self.unstick_toward(tx_wire, [center.0, center.1, center.2], near, true)
                .await?;
        }
        Ok(())
    }

    /// The drops the bot can still fetch for its section: in its boxes or right beside them, nearest first.
    fn nearest_section_drop(&self) -> Option<(i32, [f64; 3], f64)> {
        let lease = self.active_lease.as_ref()?;
        let p = self.pose.xyz;
        self.entities
            .by_id
            .values()
            .filter(|e| {
                e.is_item
                    && !lease.collect.given_up.contains(&e.id)
                    && lease.boxes.iter().any(|b| drop_belongs(b, e.xyz))
            })
            .map(|e| {
                let d = ((e.xyz[0] - p[0]).powi(2)
                    + (e.xyz[1] - p[1]).powi(2)
                    + (e.xyz[2] - p[2]).powi(2))
                .sqrt();
                // (the drop it is on its way to stays the target: two about as far off would take turns)
                let going = lease.collect.item == Some(e.id);
                (e.id, e.xyz, d, if going { d - 1.5 } else { d })
            })
            .filter(|(_, _, d, _)| *d <= 28.0)
            .min_by(|a, b| a.3.total_cmp(&b.3))
            .map(|(id, xyz, d, _)| (id, xyz, d))
    }

    /// Whether a walk leads to any of the section's drops that are not given up.
    fn drop_in_walk(&self) -> bool {
        let Some(lease) = self.active_lease.as_ref() else {
            return false;
        };
        let cells: HashSet<(i32, i32, i32)> = self
            .entities
            .by_id
            .values()
            .filter(|e| {
                e.is_item
                    && !lease.collect.given_up.contains(&e.id)
                    && lease.boxes.iter().any(|b| drop_belongs(b, e.xyz))
            })
            .map(|e| {
                nearest_standable(
                    &self.world,
                    (
                        e.xyz[0].floor() as i32,
                        e.xyz[1].floor() as i32,
                        e.xyz[2].floor() as i32,
                    ),
                )
            })
            .collect();
        way_to_any(
            &self.world,
            nearest_standable(&self.world, self.pose.block_pos()),
            &cells,
        )
    }

    /// The section is dug: walk over its drops before it is reported (the project's `pickupEnabled`). Only walks,
    /// never digs or builds for a drop. With a full inventory it goes to the dump chests, the section held, and
    /// comes back for the rest. True while the bot is at it.
    fn step_collect(&mut self) -> bool {
        let now = self.tick_num;
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            return false;
        };
        if !base.pickup || self.active_lease.as_ref().is_none_or(|l| l.collect.done) {
            return false;
        }
        let next = self.nearest_section_drop();
        let items = self.entities.by_id.values().filter(|e| e.is_item).count();
        let full = self.inv.free_player_slots() == 0;
        let dump_due = full && self.trip_dump_due(&base, false);
        let Some(lease) = &mut self.active_lease else {
            return false;
        };
        let c = &mut lease.collect;
        if c.since == 0 {
            c.since = now;
            c.items = items;
            c.progress = now;
        }
        if items != c.items {
            c.items = items;
            c.progress = now;
        }
        let trip = dump_due && next.is_some() && c.trips < COLLECT_TRIPS;
        // (the last block's drop comes a moment after the block is gone, and can be picked up half a second later)
        let waiting = next.is_none() && now < c.since + 12;
        if !waiting
            && !trip
            && (next.is_none()
                || full
                || now > c.since + COLLECT_TICKS
                || now > c.progress + COLLECT_IDLE_TICKS)
        {
            c.done = true;
            c.item = None;
            crate::ledger::emit(
                json!({"event":"collected","worker":self.name,"chunk":lease.chunk_key,
                "ticks":now - c.since,"trips":c.trips,"given_up":c.given_up.len(),"full":full,"left":next.is_some()}),
            );
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
            return false;
        }
        lease.progress_tick = now;
        self.act = Some("collect");
        if trip {
            // the time on the way does not count
            c.trips += 1;
            c.since = 0;
            c.item = None;
            // (into a tunnel it finds its own way back)
            c.back = lease.tunnel.is_none().then(|| (self.pose.block_pos(), 0));
            self.start_trip("dump".into());
            return true;
        }
        let Some((id, xyz, dist)) = next else {
            return true;
        };
        c.item = Some(id);
        let cell = (
            xyz[0].floor() as i32,
            xyz[1].floor() as i32,
            xyz[2].floor() as i32,
        );
        if self.stall_ticks((cell.0, cell.1 - 4096, cell.2), dist) > 60 {
            // (from the bottom of the shaft it had dropped into it gave up 23 drops one by one, 3 s each)
            // in a hole beside the pit with a way in and none out it still gave up 33 drops one by one, 100 s
            let at = self.pose.block_pos();
            let again = self.active_lease.as_mut().map_or(0, |l| {
                let (p, n) = l.collect.stuck;
                let same = n > 0
                    && (p.0 - at.0).abs() <= 3
                    && (p.1 - at.1).abs() <= 3
                    && (p.2 - at.2).abs() <= 3;
                l.collect.stuck = if same {
                    (p, n.saturating_add(1))
                } else {
                    (at, 1)
                };
                l.collect.stuck.1
            });
            let cut_off =
                again >= 2 && self.stepper.on_ground && (again >= 6 || !self.drop_in_walk());
            let climbs = self.active_lease.as_ref().map_or(0, |l| l.collect.climbs);
            if climbs < 3
                && self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.tunnel.is_none())
                && self.stepper.on_ground
                && self.inv.has_placeable_block(None)
                && (cut_off || self.in_pocket())
                && self.start_climb_out()
            {
                if let Some(l) = &mut self.active_lease {
                    l.collect.climbs += 1;
                    l.collect.stuck.1 = 0;
                }
                self.chase = None;
                return true;
            }
            // no closer in 3 s: leave it and the others in its cell (all of them with no way to any)
            let in_cell: Vec<i32> = self
                .entities
                .by_id
                .values()
                .filter(|e| {
                    e.is_item
                        && (cut_off
                            || [0, 1, 2]
                                .iter()
                                .all(|&i| e.xyz[i].floor() == xyz[i].floor()))
                })
                .map(|e| e.id)
                .collect();
            if let Some(l) = &mut self.active_lease {
                l.collect.given_up.extend(in_cell);
            }
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
            return true;
        }
        let goal = nearest_standable(&self.world, cell);
        let _ = self.walk_toward_exact(goal);
        true
    }

    async fn step_lease_work(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.step_uncrowd() {
            return Ok(());
        }
        if self.step_job_lease(tx_wire).await? {
            return Ok(());
        }
        if self.step_tunnel(tx_wire).await? {
            return Ok(());
        }

        let now = self.tick_num;
        if let Some(l) = self.active_lease.as_mut().filter(|l| !l.spared.is_empty()) {
            let over: Vec<_> = l
                .spared
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(c, _)| *c)
                .collect();
            for c in over {
                l.spared.remove(&c);
                l.skipped.remove(&c);
            }
        }
        let now_millis = now_ms();
        let (loaded, center, kind, next_target, travelling, own_since, own_next) = {
            let lease = self.active_lease.as_ref().unwrap();
            if now_millis >= lease.assignment.expires_ms {
                self.pending_break = None;
                self.stepper.clear_path();
                return Ok(());
            }
            let loaded = lease.boxes.iter().all(|b| self.world.is_box_loaded(b));
            // far from every box the bot is travelling, loaded or not: in work mode two 64-bot trench bots
            // sealed in a water cave 50 off skipped the section's blocks one by one for 10+ minutes, with
            // neither the travel watchdog nor travel's leave to dig its way out
            let (px, pz) = (self.pose.xyz[0], self.pose.xyz[2]);
            let box_dist = lease
                .boxes
                .iter()
                .map(|b| {
                    let dx = (f64::from(b.x) - px)
                        .max(px - f64::from(b.east + 1))
                        .max(0.0);
                    let dz = (f64::from(b.z) - pz)
                        .max(pz - f64::from(b.south + 1))
                        .max(0.0);
                    dx.hypot(dz)
                })
                .fold(f64::MAX, f64::min);
            // (a margin: at 19-20 off a bot in a water pit flipped between travel's path west and work's
            // path east every few ticks and followed neither, 4 bots in a row on one section)
            // (on the way round to one of its blocks it goes on: 20 off travel took over and led it back)
            let on_way = self.stepper.has_path()
                && self
                    .path_target
                    .is_some_and(|t| in_any_box(&lease.boxes, t.0, t.1, t.2));
            let far = lease.tunnel.is_none()
                && box_dist
                    > match (lease.travelling, on_way) {
                        (true, _) => 12.0,
                        (_, true) => 40.0,
                        _ => 20.0,
                    };
            let b0 = lease.boxes[0];
            let center = (
                (b0.x + b0.east).div_euclid(2),
                b0.top + 1,
                (b0.z + b0.south).div_euclid(2),
            );
            let target = if loaded {
                match lease.kind.as_str() {
                    "CLEAR_TREES" => pick_tree_log_target(
                        &self.world,
                        &lease.boxes,
                        &lease.skipped,
                        &self.pose,
                        self.chase.map(|c| c.0),
                    ),
                    "MINE" if !lease.mine_blocks.is_empty() => pick_mine_target(
                        &self.world,
                        &lease.boxes,
                        &lease.mine_blocks,
                        &lease.skipped,
                        &self.pose,
                        self.chase.map(|c| c.0),
                    ),
                    // a break under way goes on: two blocks at the edge of reach with near-equal scores
                    // swapped every tick, each swap restarted the break, and a 64-bot trench bot stood
                    // there for the rest of the run with neither mined
                    _ if self.pending_break.as_ref().is_some_and(|pb| {
                        self.tick_num < pb.started_tick + pb.expected_ticks * 3 + 60
                            && self.world.is_solid(pb.pos.0, pb.pos.1, pb.pos.2)
                            && in_any_box(&lease.boxes, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !lease.skipped.contains(&pb.pos)
                            && !self
                                .world
                                .touches_fluid_side_or_top(pb.pos.0, pb.pos.1, pb.pos.2)
                    }) =>
                    {
                        self.pending_break.as_ref().map(|pb| pb.pos)
                    }
                    // during a pillar jump keep the target the pillar is for (see the clear step)
                    _ if self.tick_num < self.pillar_jump_until + 20
                        && self.chase.is_some_and(|c| {
                            let t = c.0;
                            !lease.skipped.contains(&t)
                                && self.world.is_solid(t.0, t.1, t.2)
                                && lease.boxes.iter().any(|b| {
                                    (b.x..=b.east).contains(&t.0)
                                        && (b.y..=b.top).contains(&t.1)
                                        && (b.z..=b.south).contains(&t.2)
                                })
                        }) =>
                    {
                        self.chase.map(|c| c.0)
                    }
                    _ if lease.kind == "CLEAR_AREA"
                        && self.hold_target.is_some_and(|(g, until)| {
                            self.tick_num < until
                                && self.world.is_solid(g.0, g.1, g.2)
                                && in_any_box(&lease.boxes, g.0, g.1, g.2)
                                && !lease.skipped.contains(&g)
                                && !self.world.touches_fluid_side_or_top(g.0, g.1, g.2)
                        }) =>
                    {
                        self.hold_target.map(|h| h.0)
                    }
                    // the block the reach search walked or climbed to reach goes first
                    _ if lease.kind == "CLEAR_AREA"
                        && self.reach_goal.is_some_and(|g| {
                            self.world.is_solid(g.0, g.1, g.2)
                                && in_any_box(&lease.boxes, g.0, g.1, g.2)
                                && !lease.skipped.contains(&g)
                                && !self.world.touches_fluid_side_or_top(g.0, g.1, g.2)
                        }) =>
                    {
                        self.reach_goal
                    }
                    _ => pick_clear_target(
                        &self.world,
                        &lease.boxes,
                        &[],
                        Some((
                            &lease.assignment,
                            &self.work_world,
                            &lease.chunk_key,
                            lease.lease_epoch,
                            now_millis,
                            &self.lock_boxes,
                        )),
                        &lease.skipped,
                        &self.pose,
                        false,
                        self.chase.map(|c| c.0),
                        &|state| self.inv.held_is_best(state),
                        self.tick_num >= self.layers_off_until,
                    ),
                }
            } else {
                None
            };
            // only its own blocks left: with those above and beside the section from the top down, below. (Up a new tower to one
            // of its old blocks over the section, a bot found the tower's foot in the section, dug that first and began
            // again, each time with more left above: S1 Airport)
            let only_own = loaded
                && lease.kind == "CLEAR_AREA"
                && target.is_none_or(|t| {
                    self.world.own_placed.contains(&t)
                        && only_own_dry(
                            &self.world,
                            &lease.boxes,
                            &lease.skipped,
                            &self.world.own_placed,
                        )
                });
            let since = if only_own {
                lease.own_since.unwrap_or(self.tick_num)
            } else {
                self.tick_num
            };
            // (three minutes of that: what is left in the section, and done. The server's audit opens others again)
            let long = self.tick_num > since + 3600;
            let nearest = target;
            let target = target.filter(|t| {
                // (not the one it was sent to from its footing, below: the two took turns, and two bots stood still for good)
                !only_own || long || self.reach_goal == Some(*t)
            });
            // the section is clear: take down this bot's own pillars and steps nearby, top first
            // (not while it fetches the drops: a drop on one side and a pillar on the other took turns every tick, and the
            // bot paced on one spot until the job timed out)
            let collecting = lease.collect.since > 0 && !lease.collect.done;
            let mut own_next = None;
            let target = if target.is_none() && loaded && !long && !collecting {
                let feet = self.pose.block_pos();
                let cave = |c: &(i32, i32, i32)| {
                    lease.tunnel.as_ref().is_some_and(|t| {
                        t.in_a_cave(&self.world, *c) || !t.in_range(&lease.boxes, *c)
                    })
                };
                // (the one under way stays it: the way to a block 24 off led out of the pit, past the 24, another one came
                // first from there, and the bot turned round every few steps until the job timed out)
                let kept = self.own_target.filter(|c| {
                    self.world.own_placed.contains(c)
                        && !lease.skipped.contains(c)
                        && self.world.is_solid(c.0, c.1, c.2)
                        && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                        && (c.0 - feet.0).abs().max((c.2 - feet.2).abs()) <= 64
                        && !cave(c)
                });
                let top = kept.or_else(|| self.world.own_placed
                    .iter()
                    .filter(|c| {
                        !lease.skipped.contains(c)
                            && self.world.is_solid(c.0, c.1, c.2)
                            && !cave(c)
                            && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                            // (steps it left in a cave far below stay, but none in the pit the job digs)
                            && (c.1 >= feet.1 - 8 || self.dry.in_area(**c))
                            && (c.0 - feet.0).abs() <= 24
                            && (c.2 - feet.2).abs() <= 24
                            && !self.lock_boxes.iter().any(|l| l.protects(&self.work_world, c.0, c.2))
                    })
                    // (those near it first: highest first everywhere, one went to and fro between two heaps 15 apart, over new
                    // blocks each time: S1 End Portal)
                    .max_by_key(|c| {
                        let d = (c.0 - feet.0).abs() + (c.2 - feet.2).abs();
                        (d <= 6, c.1, std::cmp::Reverse(d), *c)
                    })
                    .copied());
                own_next = top;
                top.or(nearest)
            } else {
                target.or(nearest)
            };
            // (a section with nothing left is done from afar: 9 in 10 of the trench's sections are)
            // (its own blocks outside the section are work wherever they are: on the way to them it stood on the last one
            // for minutes, as travel never digs)
            let far = far && target.is_some_and(|t| in_any_box(&lease.boxes, t.0, t.1, t.2));
            let loaded = loaded && !(far && target.is_some());
            (
                loaded,
                center,
                lease.kind.clone(),
                target,
                far && target.is_some(),
                only_own.then_some(since),
                own_next,
            )
        };
        let l = self.active_lease.as_mut().unwrap();
        l.travelling = travelling;
        l.own_since = own_since;
        // (the same one while it is there: at the rim the nearest block was one or another with every step, each change began
        // the count of time with no way anew, and four bots in a row paced above the section, never on their way down)
        let next_target = match (travelling, next_target) {
            (true, Some(t)) => {
                let kept = l.heading.filter(|h| {
                    // (its own pillars beside the section too: they are looked for up to 24 off, and with each step one came into
                    // that and went out of it again, for four minutes)
                    let ours =
                        in_any_box(&l.boxes, h.0, h.1, h.2) || self.world.own_placed.contains(h);
                    ours && self.world.is_solid(h.0, h.1, h.2) && !l.skipped.contains(h)
                });
                l.heading = kept.or(Some(t));
                l.heading
            }
            (_, t) => {
                l.heading = None;
                t
            }
        };
        self.own_target = own_next;
        // a far section with work: travel to its next block, not the box top's centre (in the open trench
        // that is a cell in the air, no path ends there, and a 4-bot trench bot wandered 35 off for minutes)
        let center = match (travelling, next_target) {
            (true, Some(t)) => (t.0, t.1, t.2),
            _ => center,
        };
        // from far off over ground, a section that is not loaded yet too: aimed at one 40 down, the way led through the caves
        // between the base and it (S1 End Portal, a dozen bots)
        let far_off = (f64::from(center.0) - self.pose.xyz[0])
            .hypot(f64::from(center.2) - self.pose.xyz[2])
            > 64.0;
        // (and at one place all the way: 100 off the section came into sight and went out of it again every few steps, its next
        // block one way and its middle the other, and a bot ran to and fro there for minutes)
        let l = self.active_lease.as_mut().unwrap();
        l.aim = if far_off {
            l.aim.or(Some((center.0, center.2)))
        } else {
            None
        };
        let center = match l.aim {
            Some((x, z)) => (
                x,
                over_ground(&self.world, self.pose.block_pos(), (x, center.1, z)),
                z,
            ),
            None => center,
        };

        if !loaded {
            return self.step_travel(tx_wire, center).await;
        }

        let Some(target) = next_target else {
            if self.tick_num < self.settle_until_tick
                || !self.active_lease.as_ref().unwrap().spared.is_empty()
            {
                return Ok(());
            }
            // Dry blocks are all mined. Fluid in the boxes (a lava pool in the trench) and the blocks beside
            // it are left: fill every fluid cell in the boxes, and every fluid cell beside them, with a
            // block. The fills are dry blocks then, and the pick above mines them with the rest.
            if kind == "CLEAR_AREA" && self.step_lease_plug(tx_wire, false).await? {
                return Ok(());
            }
            if self.tunnel_torches(tx_wire).await? {
                return Ok(());
            }
            if self.tunnel_in(tx_wire).await? {
                return Ok(());
            }
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            // taken over from a bot that died: all dug, seen from a hundred blocks off, and its drops (and all it carried)
            // lay out of sight. There once before the section is reported
            let pickup = self.base.as_ref().is_some_and(|b| b.1.pickup);
            let me = self.pose.block_pos();
            if let Some(l) = self.active_lease.as_mut().filter(|l| {
                pickup
                    && l.kind == "CLEAR_AREA"
                    && l.tunnel.is_none()
                    && l.lease_epoch > 1
                    && !l.collect.visited
            }) {
                l.collect.visited = true;
                if let Some(b) = l.boxes.first().filter(|_| l.collect.back.is_none()) {
                    let mid = ((b.x + b.east) / 2, b.y, (b.z + b.south) / 2);
                    if (me.0 - mid.0).abs() + (me.2 - mid.2).abs() > 16 {
                        l.collect.back = Some((mid, 0));
                    }
                }
            }
            // back from the chests to where the drops lie
            if let Some((at, until)) = self.active_lease.as_ref().and_then(|l| l.collect.back) {
                let p = self.pose.block_pos();
                let near = (p.0 - at.0).abs() + (p.2 - at.2).abs() <= 8 && (p.1 - at.1).abs() <= 6;
                let now = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.collect.back = match until {
                        _ if near => None,
                        0 => Some((at, now + 1200)),
                        u if now > u => None,
                        u => Some((at, u)),
                    };
                    if l.collect.back.is_some() {
                        l.progress_tick = now;
                    }
                }
                if !near && (until == 0 || now <= until) {
                    self.act = Some("collect");
                    return self.step_travel(tx_wire, at).await;
                }
            }
            if self.step_collect() {
                return Ok(());
            }
            let lease = self.active_lease.take().unwrap();
            {
                let mut own = std::mem::take(&mut self.world.own_placed);
                own.retain(|c| self.world.is_solid(c.0, c.1, c.2));
                self.world.own_placed = own;
            }
            // own pillar blocks given up on outside the section do not hold the section back
            let left = lease
                .skipped
                .iter()
                .filter(|c| in_any_box(&lease.boxes, c.0, c.1, c.2))
                .count();
            let (outcome, reason) = if left == 0 {
                let dark = lease.tunnel.as_ref().map_or(0, |t| t.no_torch);
                let holes = lease.tunnel.as_ref().map_or(0, |t| t.no_blocks);
                if holes > 0 {
                    (
                        "DEFERRED".to_owned(),
                        format!("no blocks to close holes with: {holes} open"),
                    )
                } else if dark > 0 {
                    // (for a bot that has some)
                    ("DEFERRED".to_owned(), format!("no torches: {dark} missing"))
                } else {
                    ("DONE".to_owned(), "cleared".to_owned())
                }
            } else {
                (
                    "DEFERRED".to_owned(),
                    format!("{left} unbreakable block(s)"),
                )
            };
            self.report_lease(tx_wire, lease, outcome, reason).await?;
            return Ok(());
        };

        if kind == "CLEAR_AREA" && self.step_on_work_way(tx_wire).await? {
            // (the way is no time held up)
            let now = self.tick_num;
            self.active_lease.as_mut().unwrap().held_skip_tick = now;
            return Ok(());
        }
        // on its way to water left hanging over the pit: the bridge and the pillar it builds to get there stay until the
        // water is plugged (it mined each of these blocks at once and placed it again, for the whole minute)
        if kind == "CLEAR_AREA"
            && self.world.own_placed.contains(&target)
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.plug_chase.is_some())
        {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            if self.step_lease_plug(tx_wire, false).await? {
                return Ok(());
            }
        }
        // on its own pillar, or on its way down with one: the block it stands on, none further down. (It dug the pillar away
        // under that one, had to put a block back to get down, dug that in the same tick and put it back, 160 times in ten
        // seconds: S1 Airport)
        let feet = self.pose.block_pos();
        let under = (feet.0, feet.1 - 1, feet.2);
        let rides = self.world.own_placed.contains(&under)
            && self.world.is_solid(under.0, under.1, under.2)
            || self.lowering() == Some(under);
        let target = if kind == "CLEAR_AREA"
            && rides
            && (target.0, target.2) == (under.0, under.2)
            && target.1 < under.1
        {
            under
        } else {
            target
        };
        // (5 minutes with nothing dug: on to where the section is handed back)
        let quiet = self
            .active_lease
            .as_ref()
            .is_some_and(|l| self.tick_num > l.started_tick.max(l.progress_tick) + 6000);
        let pit = kind == "CLEAR_AREA"
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.tunnel.is_none());
        if pit && !self.stepper.in_water && !quiet {
            let me = self.pose.xyz;
            if would_fall(&self.world, me, target, NO_HARM) {
                // its own step or pillar, or the last of an island: what else is in reach first, then down with it, a block
                // under it each time. (Six bots dug the block under their feet and fell up to 34 deep; one that went to dig
                // it from elsewhere went to and fro between the last two blocks for two hours: S1 Airport)
                if self.pending_break.as_ref().is_some_and(|p| p.pos == target) {
                    self.pending_break = None;
                    self.maybe_abort_break(tx_wire, target).await?;
                }
                if !self.stepper.on_ground {
                    return Ok(());
                }
                if let Some(c) = self.other_in_reach(target) {
                    self.reach_goal = Some(c);
                    return Ok(());
                }
                if self.step_lower(tx_wire, target).await? {
                    return Ok(());
                }
                if would_fall(&self.world, me, target, self.health) {
                    self.spare(target);
                    return Ok(());
                }
            }
            if self.stepper.on_ground
                && self
                    .pending_places
                    .iter()
                    .any(|p| p.target == (target.0, target.1 - 1, target.2))
                && dug_from_under(&self.world, me, target, false)
            {
                // (the block it is to land on: when the server has taken it)
                return Ok(());
            }
            if dug_from_under(&self.world, me, target, self.stepper.on_ground)
                && self.tick_num >= self.pillar_jump_until
            {
                // (down its pillar: the next block when it has landed on it, or the falls add up)
                return Ok(());
            }
            if self.drops_a_bot(target) {
                self.spare(target);
                return Ok(());
            }
        }
        // the water beside the section is closed in passing, while the wall is in reach: once the section was dug the bot
        // stood 10 under it
        if pit
            && self.pending_break.is_none()
            && self.stepper.on_ground
            && self.inv.has_placeable_block(None)
        {
            let closing = self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.plug_chase.is_some());
            if (closing || self.tick_num % 10 == 0) && self.step_lease_plug(tx_wire, true).await? {
                return Ok(());
            }
        }

        // swimming with the target out of reach: plug the water in reach first, a floor to stand and pillar
        // on (16-bot trench: bots in a water pit under the floor carved at its walls for 10+ minutes; the
        // plug came only once no dry block was left, and the dry ones were out of reach from the water)
        let feet = self.pose.block_pos();
        // (floating at the surface the feet cell is air over the water: in_water is not set)
        let swimming = self.stepper.in_water
            || (!self.stepper.on_ground
                && (self.world.is_fluid(feet.0, feet.1, feet.2)
                    || self.world.is_fluid(feet.0, feet.1 - 1, feet.2)));
        // out of a pool beside the job and onto dry ground: the bot that had plugged its sources stayed in what was left
        // of it and dug the job from there, afloat, for 150 s
        if kind == "CLEAR_AREA" && swimming && self.go_ashore(feet) {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            return Ok(());
        }
        if (kind == "CLEAR_AREA" || kind == "CLEAR_TREES")
            && swimming
            && self.pending_break.is_none()
        {
            let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
            if dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) > 4.5
                && self.inv.has_placeable_block(None)
            {
                // (a tree job leaves the ponds in its boxes alone but for the block it stands on)
                if kind == "CLEAR_AREA" && self.step_lease_plug(tx_wire, true).await? {
                    return Ok(());
                }
                // out of the water to dry ground by the target
                if kind == "CLEAR_AREA" && self.step_work_way(tx_wire, target).await? {
                    return Ok(());
                }
                // a pit under the job (water at y62, the boxes from 69): no plug cell; a block in the water
                // at the feet or beside them, toward the target, to stand on and pillar from
                if target.1 > feet.1 + 1
                    && self.tick_num >= self.place_cooldown_until
                    && self.tick_num >= self.water_step_off_until
                {
                    // its own cell only with room to jump over the block
                    let can_jump = !self.world.is_solid(feet.0, feet.1 + 2, feet.2);
                    let mut best: Option<(i32, (i32, i32, i32))> = None;
                    for dy in [-1, 0] {
                        for dz in -1..=1 {
                            for dx in -1..=1 {
                                let c = (feet.0 + dx, feet.1 + dy, feet.2 + dz);
                                if !self.world.is_fluid(c.0, c.1, c.2)
                                    || (!can_jump && dy == 0 && dx == 0 && dz == 0)
                                    || self.world.is_solid(c.0, c.1 + 1, c.2)
                                    || self.world.find_place_support(c.0, c.1, c.2).is_none()
                                {
                                    continue;
                                }
                                let d =
                                    (target.0 - c.0).abs() + (target.2 - c.2).abs() + (dy + 1) * 2;
                                if best.is_none_or(|b| d < b.0) {
                                    best = Some((d, c));
                                }
                            }
                        }
                    }
                    if let Some((_, c)) = best {
                        let r = self.try_place_block(tx_wire, c, None).await?;
                        if matches!(r, PlaceOutcome::Placed) || self.water_step_tries.0 != c {
                            self.water_step_tries = (c, 0);
                        } else {
                            self.water_step_tries.1 += 1;
                            if self.water_step_tries.1 >= 60 {
                                self.water_step_tries.1 = 0;
                                self.water_step_off_until = self.tick_num + 200;
                            }
                        }
                        if self.tick_num % 20 == 0 || matches!(r, PlaceOutcome::Placed) {
                            crate::ledger::emit(
                                json!({"event":"water_step","worker":self.name,"cell":[c.0,c.1,c.2],"result":format!("{r:?}"),
                                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                            );
                        }
                        if matches!(r, PlaceOutcome::Placed) {
                            // stand on it: walk onto the new block
                            self.stepper.set_path(vec![(c.0, c.1 + 1, c.2)]);
                            self.path_target = None;
                            return Ok(());
                        }
                        if matches!(r, PlaceOutcome::NeedJumpWait | PlaceOutcome::Cooldown) {
                            return Ok(());
                        }
                    }
                }
            }
        }

        // (trees too: three tree sections of 11,200 were held for good by bots floating under a log 6 up)
        if kind == "CLEAR_AREA" || kind == "CLEAR_TREES" {
            if !matches!(self.target_since, Some((t, _)) if t == target) {
                // the last target is gone: a block of the section was mined (not one the bot placed: a
                // bot in a pocket pillared, mined its pillar block and pillared again, and each of those
                // counted, so the skip never came; 64-bot run, 5+ min on oak leaves 6 up)
                if let Some((t, _)) = self.target_since {
                    if !self.world.is_solid(t.0, t.1, t.2) && !self.world.own_placed.contains(&t) {
                        let now = self.tick_num;
                        if let Some(l) = &mut self.active_lease {
                            l.progress_tick = now;
                        }
                    }
                }
                self.target_since = Some((target, self.tick_num));
            }
            // 5 minutes with no block of the section mined: hand it back for another bot (a 64-bot trench bot
            // held its section the whole run from a water shaft 12 under the floor, skipping a block a minute)
            let quiet = {
                let l = self.active_lease.as_ref().unwrap();
                l.started_tick.max(l.progress_tick)
            };
            if self.tick_num > quiet + 6000 {
                crate::ledger::emit(
                    json!({"event":"lease_unreached","worker":self.name,"why":"no progress",
                        "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                );
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                let lease = self.active_lease.take().unwrap();
                self.chase = None;
                self.report_lease(
                    tx_wire,
                    lease,
                    "DEFERRED".to_owned(),
                    "could not reach the chunk: no block mined in 5 minutes".to_owned(),
                )
                .await?;
                return Ok(());
            }
            // a minute with no block mined in the section: whatever holds it (a break that never lands, a
            // chase that never stalls out, two targets taking turns, a reach walk back and forth between
            // two cells), skip the target and leave it to the DEFERRED report and the server's audit
            let since = {
                let l = self.active_lease.as_ref().unwrap();
                l.started_tick.max(l.held_skip_tick).max(l.progress_tick)
            };
            if self.tick_num > since + 1200 {
                if let Some(l) = &mut self.active_lease {
                    l.held_skip_tick = self.tick_num;
                }
                self.log_skip(target, "held 60 s");
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                if let Some(lease) = &mut self.active_lease {
                    lease.skipped.insert(target);
                }
                self.target_since = None;
                self.chase = None;
                return Ok(());
            }
            // a path the bot does not move along (in a pit, the next waypoint a step it cannot take) and no
            // break under way: 10 s without a block of movement drops the path and runs the fallbacks
            // (4-bot trench: a bot stood 190 s in a stone pit with a path, replanning every target)
            let p = self.pose.xyz;
            let m = self.moved_at.0;
            // net movement: shuffling between two cells 2 apart (a path it cannot follow) is no progress
            if ((p[0] - m[0]).powi(2) + (p[1] - m[1]).powi(2) + (p[2] - m[2]).powi(2)).sqrt() >= 2.5
            {
                self.moved_at = (p, self.tick_num);
            } else if self.pending_break.is_none()
                && self.tick_num > self.moved_at.1 + 200
                && self.tick_num > self.last_dig_tick + 200
                && self.tick_num >= self.pillar_jump_until + 20
            {
                crate::ledger::emit(
                    json!({"event":"no_move","worker":self.name,"target":[target.0,target.1,target.2],
                        "pos":[p[0],p[1],p[2]],"has_path":self.stepper.has_path()}),
                );
                self.moved_at = (p, self.tick_num);
                self.stepper.clear_path();
                self.path_target = None;
                self.reach_walk_until = 0;
                self.reach_search_after = self.tick_num + 100;
                self.unstick_toward(tx_wire, [target.0, target.1 - 1, target.2], true, false)
                    .await?;
                return Ok(());
            }
        }
        if kind == "CLEAR_AREA" {
            if self.step_reach_walk(target) {
                return Ok(());
            }
            if let Some((cx, cz, t)) = self.reach_pillar {
                let feet = self.pose.block_pos();
                let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
                let in_reach =
                    dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) <= 4.3;
                if t != target
                    || in_reach
                    || !self.world.is_solid(t.0, t.1, t.2)
                    || !self.inv.has_placeable_block(None)
                {
                    self.reach_pillar = None;
                } else if feet.0 == cx && feet.2 == cz && !self.stepper.has_path() {
                    if self.stepper.on_ground && feet.1 > self.reach_pillar_rise.0 {
                        if self.reach_pillar_rise.0 != i32::MIN {
                            if let Some(l) = self.active_lease.as_mut() {
                                // every block up is progress for the 60 s skip
                                l.progress_tick = self.tick_num;
                            }
                        }
                        self.reach_pillar_rise = (feet.1, self.tick_num);
                    }
                    if self.tick_num > self.reach_pillar_rise.1 + 200 {
                        // 10 s without a block up (another bot in the cell, no support): the chase decides
                        self.reach_pillar = None;
                    } else {
                        self.chase = None;
                        self.unstick_toward(
                            tx_wire,
                            [target.0, target.1 - 1, target.2],
                            true,
                            false,
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
            if std::mem::take(&mut self.reach_on_own_pillar) {
                // on top of its own pillar with nothing in reach from there or from anywhere it can walk to
                // (a pillar top 5 over the floor drops further than a path step): ride the pillar down, and
                // the search from the floor finds a pillar spot by the wall (two 16-bot trench bots stood on
                // their pillars 5 from the wall for 10+ minutes, skipping a block a minute)
                let feet = self.pose.block_pos();
                let r = self
                    .drive_break(tx_wire, (feet.0, feet.1 - 1, feet.2))
                    .await?;
                if r != DigResult::Breaking {
                    // one try a block: the column ends at the first block that is not a pillar block
                    self.pillar_cells.remove(&(feet.0, feet.1 - 1, feet.2));
                }
                if r == DigResult::Breaking {
                    self.reach_on_own_pillar = true;
                    return Ok(());
                }
                crate::ledger::emit(
                    json!({"event":"pillar_down","worker":self.name,"pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                        "result":format!("{r:?}")}),
                );
            }
        }

        if self.tick_num % 100 == 0 {
            let feet = self.pose.block_pos();
            let below = self.world.block_name(feet.0, feet.1 - 1, feet.2);
            let (key, skipped) = self.active_lease.as_ref().map_or((String::new(), 0), |l| {
                (l.chunk_key.clone(), l.skipped.len())
            });
            crate::ledger::emit(
                json!({"event":"lease_work","worker":self.name,"key":key,"target":[target.0,target.1,target.2],
                    "block":self.world.block_name(target.0,target.1,target.2),
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"has_path":self.stepper.has_path(),
                    "pending_break":self.pending_break.as_ref().map(|p| [p.pos.0,p.pos.1,p.pos.2]),
                    "skipped":skipped,"chase":self.chase.map(|c| self.tick_num.saturating_sub(c.2)),
                    "ground":self.stepper.on_ground,"teleports":self.teleports,
                    "path_target":self.path_target.map(|t| [t.0,t.1,t.2]),
                    "next":self.stepper.waypoints.iter().take(3).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                    "below":below}),
            );
        }
        match self.drive_break(tx_wire, target).await? {
            DigResult::Breaking => self.last_dig_tick = self.tick_num,
            DigResult::Done => {
                self.last_dig_tick = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = self.tick_num;
                }
            }
            // a kept pillar target that turned wet: pick again
            DigResult::Wet => self.chase = None,
            DigResult::Unbreakable => {
                if let Some(lease) = &mut self.active_lease {
                    lease.skipped.insert(target);
                }
            }
            DigResult::OutOfReach => {
                // no closer for 3 s: down the wall, up it or through what is left standing
                let held = self
                    .chase
                    .is_some_and(|c| c.0 == target && self.tick_num > c.2 + 60);
                if held
                    && kind == "CLEAR_AREA"
                    && self.stepper.on_ground
                    && self.step_work_way(tx_wire, target).await?
                {
                    return Ok(());
                }
                if self.chase_out_of_reach(tx_wire, target).await? {
                    self.log_skip(target, "out of reach");
                    // (what is in reach meanwhile: one bot gave up block after block on top of a section, 22 s each,
                    // with 1400 to dig beside it)
                    self.layers_off_until = self.tick_num + 600;
                    if let Some(lease) = &mut self.active_lease {
                        lease.skipped.insert(target);
                    }
                }
            }
        }
        Ok(())
    }

    /// The server has answered the use half a second ago and the bot is not eating. Counted from the answer: on a
    /// server 30 s behind, two bites given up after 8 of the bot's own ticks each put eating off for 30 s, and a bot
    /// starved with food in hand (eat_work).
    fn bite_refused(&self, start_food: i32) -> bool {
        self.eat_acked.is_some_and(|t| self.tick_num >= t + 10)
            && self.living_flags & 1 == 0
            && self.food <= start_food
    }

    /// When a bite ends at the latest: LEASE_EAT_TICKS after the server's answer.
    fn bite_until(&self, until: u64) -> u64 {
        self.eat_acked
            .map_or(until, |t| until.min(t + LEASE_EAT_TICKS))
    }

    async fn start_eating(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some((choice, offhand)) = self.inv.find_food(self.health) else {
            return Ok(false);
        };
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
        self.release_bow(tx_wire).await?;
        self.stepper.clear_path();
        if !offhand {
            self.select_slot_choice(tx_wire, choice).await?;
        }
        self.block_seq += 1;
        let hand = if offhand { 1 } else { 0 };
        tx_wire
            .send(
                SB_USE_ITEM,
                &encode_use_item(
                    hand,
                    self.block_seq,
                    self.pose.angles[0],
                    self.pose.angles[1],
                ),
            )
            .await?;
        if let Some(s) = &mut self.active_suite {
            s.eating_start_food = self.food;
            s.eating_until_tick = self.tick_num + ACTION_ACK_TICKS;
        } else {
            self.lease_eat_start = self.food;
            self.lease_eat_until = self.tick_num + ACTION_ACK_TICKS;
        }
        self.eat_seq = self.block_seq;
        self.eat_acked = None;
        crate::ledger::emit(
            json!({"event":"eat","worker":self.name,"food":self.food,"fails":self.eat_fail,"choice":format!("{choice:?}"),"offhand":offhand,
                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone())}),
        );
        Ok(true)
    }

    /// What the bot should take on a base trip: the project's `want` kinds below their count (with `fill`)
    /// or low (without: no tool of the kind, food or a keep block under a quarter), then `keep` blocks.
    fn trip_kinds(&self, base: &BasePlan, fill: bool, keep_only: bool) -> Vec<String> {
        let now = self.tick_num;
        let mut out = Vec::new();
        let low = |k: &str, have: u32, n: u32| {
            if fill {
                have < n
            } else if crate::inventory::tool_category(k).is_some() {
                have == 0
            } else {
                have < (n / 4).max(1)
            }
        };
        let only = self.trip.as_ref().and_then(|t| t.only);
        let restock = base.restock || only == Some(TripPart::Restock);
        if fill && only.is_none() {
            out.extend(
                self.job_need
                    .iter()
                    .filter(|(k, n)| self.inv.count_kind(k) < *n)
                    .map(|(k, _)| k.clone()),
            );
        }
        if restock && !keep_only {
            for (k, n) in &base.want {
                if !fill && self.trip_unmet_until.get(k).is_some_and(|t| *t > now) {
                    continue;
                }
                if low(k, self.inv.count_kind(k), *n) {
                    out.push(k.clone());
                }
            }
        }
        if restock && (keep_only || !fill) {
            for (k, n) in &base.keep {
                if !fill && self.trip_unmet_until.get(k).is_some_and(|t| *t > now) {
                    continue;
                }
                if low(k, self.inv.count_kind(k), *n) {
                    out.push(k.clone());
                }
            }
        }
        out
    }

    /// What a trip leaves in the bot's hands: the project's counts, and all of what the job under way needs.
    fn trip_keep(&self, base: &BasePlan) -> Vec<(String, u32)> {
        let need = self.job_need.iter().map(|(k, _)| (k.clone(), u32::MAX));
        base.keep
            .iter()
            .chain(&base.want)
            .cloned()
            .chain(need)
            .collect()
    }

    fn trip_dump_due(&self, base: &BasePlan, fill: bool) -> bool {
        let keep = self.trip_keep(base);
        (base.dump_on
            || self
                .trip
                .as_ref()
                .is_some_and(|t| t.only == Some(TripPart::Dump)))
            && !(base.dump.0.is_empty() && base.dump.1.is_empty())
            && (fill
                || self
                    .trip_unmet_until
                    .get("dump")
                    .is_none_or(|t| *t <= self.tick_num))
            && self.inv.has_trip_dumpable(&keep)
            && (fill || self.inv.free_player_slots() <= base.dump_free_below)
    }

    /// Why the bot should go to the base now, if it should. `urgent`: only what stops the work (no pickaxe,
    /// a full inventory, no food while hungry), worth handing a section back for.
    fn trip_reason(&self, urgent: bool) -> Option<String> {
        let base = self.base.as_ref()?.1.clone();
        if urgent {
            // (a full inventory does not stop the digging, the drops stay on the ground: it waits for the
            // section's end)
            let kinds = self.trip_kinds(&base, false, false);
            let pick = kinds
                .iter()
                .find(|k| crate::inventory::tool_category(k) == Some("pickaxe"));
            if let Some(k) = pick.filter(|_| base.has_tools()) {
                return Some(format!("no {k}"));
            }
            if kinds.iter().any(|k| k == "food") && self.food < 14 && base.has_tools() {
                return Some("no food".into());
            }
            // a shovel or an axe when the section takes longer without it than the way there and back: a bot that had
            // lost its shovel dug a section of dirt by hand for 6 minutes, a minute from a chest with shovels
            if let Some(k) = kinds.iter().find(|k| {
                matches!(
                    crate::inventory::tool_category(k),
                    Some("shovel" | "axe" | "sword")
                ) && self.tool_pays(&base, k)
            }) {
                return Some(format!("no {k}"));
            }
            return None;
        }
        if self.trip_dump_due(&base, false) {
            return Some("dump".into());
        }
        let kinds = self.trip_kinds(&base, false, false);
        let have_src = kinds.iter().any(|k| {
            if base.keep.iter().any(|(kk, _)| kk == k) {
                base.has_scaffold() || base.has_tools()
            } else {
                base.has_tools()
            }
        });
        (!kinds.is_empty() && have_src).then(|| format!("restock {}", kinds.join(",")))
    }

    /// Whether fetching this tool costs less time than digging the rest of the section without it.
    fn tool_pays(&self, base: &BasePlan, kind: &str) -> bool {
        let (Some(lease), Some(tool)) = (
            self.active_lease.as_ref(),
            registry::find_item_by_name(kind),
        ) else {
            return false;
        };
        if !base.has_tools() || !lease.boxes.iter().all(|b| self.world.is_box_loaded(b)) {
            return false;
        }
        let me = self.pose.xyz;
        let mid = |b: &Box3| [(b.x + b.east) / 2, b.y, (b.z + b.south) / 2];
        let far = base
            .tools
            .0
            .iter()
            .copied()
            .chain(base.tools.1.iter().map(mid))
            .map(|c| (f64::from(c[0]) - me[0]).hypot(f64::from(c[2]) - me[2]))
            .fold(f64::MAX, f64::min);
        // ticks saved per block, by its state
        let mut gain: HashMap<u32, u64> = HashMap::new();
        let mut saved = 0u64;
        for b in &lease.boxes {
            for (x, y, z) in (b.y..=b.top).flat_map(|y| {
                (b.z..=b.south).flat_map(move |z| (b.x..=b.east).map(move |x| (x, y, z)))
            }) {
                let Some(state) = self.world.get_block(x, y, z) else {
                    continue;
                };
                saved += *gain.entry(state).or_insert_with(|| {
                    let info = registry::block_info(state);
                    // (what the tool is no good for saves nothing below; a sword counts for cobwebs, 20 s each by hand)
                    if info.is_unbreakable() {
                        return 0;
                    }
                    let without = self.inv.best_tool_for(state, true, false).1;
                    without.saturating_sub(registry::break_ticks(
                        state,
                        Some(tool.id),
                        0,
                        None,
                        None,
                        true,
                        false,
                    ))
                });
            }
        }
        trip_pays(saved, far)
    }

    /// Whether the bot is on a planned way there, which may lead away from the target first: round the base's wall a bot
    /// at normal speed took over 5 s to get closer, dropped its way as 'no closer' and climbed back up the wall, again
    /// and again. Not for longer than 20 s, and not when the way ends short of the target.
    fn keeps_its_way(&mut self, at: (i32, i32, i32), stalled: u64) -> bool {
        let climbing = self.stepper.has_path() && self.path_target.is_none();
        !climbing && stalled <= 400 && self.walk_toward(at)
    }

    /// Ticks without getting closer before it climbs or digs its way out: 5 s, then 1 s from step to step. Each carved
    /// step got it closer and began the 5 s again: 5.5 s a step, over a minute out of a pit 12 deep.
    fn climb_wait(&self) -> u64 {
        if self.tick_num < self.climb_until {
            20
        } else {
            100
        }
    }

    /// Walks to a place at the base (chests, a bed) and climbs or digs out when that gets no closer for 5 s, as travel to
    /// a section does. Only walking, a bot at the bottom of its own pit stood there until the step timed out.
    async fn walk_or_climb(
        &mut self,
        tx_wire: &mut WireWriter,
        at: (i32, i32, i32),
        to_bed: bool,
    ) -> Result<()> {
        let d = (f64::from(at.0) + 0.5 - self.pose.xyz[0])
            .hypot(f64::from(at.2) + 0.5 - self.pose.xyz[2]);
        let stalled = self.stall_ticks((at.0, at.1 + 12288, at.2), d);
        self.expire_fallback_path();
        if stalled > 0 && stalled % 200 == 0 {
            let p = self.pose.block_pos();
            // from the feet's floor up, each layer: its own cell, then +x, +z, -x, -z
            let round: Vec<String> = (-1..=3)
                .map(|dy| {
                    [(0, 0), (1, 0), (0, 1), (-1, 0), (0, -1)]
                        .map(|(dx, dz)| {
                            self.world
                                .block_name(p.0 + dx, p.1 + dy, p.2 + dz)
                                .unwrap_or("?")
                        })
                        .join(" ")
                })
                .collect();
            crate::ledger::emit(
                json!({"event":"walk_wait","round":round,"dig":self.pending_break.as_ref().map(|b| b.pos),"air":self.air_supply,"water":self.stepper.in_water,"worker":self.name,"to":[at.0,at.1,at.2],"pos":self.pose.xyz,"stalled":stalled,
                "path":self.stepper.waypoints.len(),"next":self.stepper.waypoints.front(),"bed":to_bed}),
            );
        }
        // (a bed is not worth a hole in the base: near it the bot only walks, and it never digs through a build for one)
        if stalled <= self.climb_wait() || (to_bed && d <= 16.0) || self.keeps_its_way(at, stalled)
        {
            self.walk_toward(at);
            return Ok(());
        }
        self.climb_until = self.tick_num + 60;
        if !(self.stepper.has_path() && self.path_target.is_none()) {
            self.stepper.clear_path();
            self.path_target = None;
            self.world.let_out = !to_bed && stalled > 160;
            // to a base out of sight up to the ground beside it first (aimed at the chest's height, it dug down and on
            // through a tunnel; with no pillar it stayed in a notch of the pit's rim: S1 End Portal)
            let sight = self.world.chunks.contains_key(&(at.0 >> 4, at.2 >> 4));
            let y = if sight {
                at.1
            } else {
                let me = self.grounded_block_pos();
                [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .map(|(dx, dz)| over_ground(&self.world, (me.0 + dx, me.1, me.2 + dz), at))
                    .max()
                    .unwrap_or(at.1)
            };
            self.unstick_toward(tx_wire, [at.0, y, at.2], d <= 6.0 || !sight, true)
                .await?;
        }
        if stalled > 400 {
            // try the planner again from wherever that got it
            self.chase = None;
        }
        Ok(())
    }

    /// Near the bed, nowhere to walk and no closer for 10 s: up in a loft or down in a hole under the floor. The work goes on
    /// without the bed, and travel finds the way out. (A bot in a creeper's hole under the base looked up at the bed for 3
    /// minutes.)
    fn no_way_to_bed(&self) -> bool {
        !self.stepper.has_path()
            && self
                .chase
                .is_some_and(|c| c.1 <= 16.0 && self.tick_num > c.2 + 200)
    }

    /// Right-click a base bed once, by day or night, to make it the respawn point (the server sets it before
    /// it checks the time). True while the bot is on its way or clicking. Gives up after 40 s.
    async fn step_spawn_bed(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let st = *self.spawn_bed.get_or_insert(SpawnBed {
            clicks: 0,
            last_click: 0,
            since: now,
            done: false,
        });
        if st.done {
            return Ok(false);
        }
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            return Ok(false);
        };
        let finish = |me: &mut Self, why: &str| {
            if let Some(s) = &mut me.spawn_bed {
                s.done = true;
            }
            crate::ledger::emit(json!({"event":"spawn_bed","worker":me.name,"why":why}));
        };
        if base.beds.is_empty() || now >= st.since + 1600 {
            finish(
                self,
                if base.beds.is_empty() {
                    "no bed in the project"
                } else {
                    "timeout"
                },
            );
            return Ok(false);
        }
        // the bed blocks that exist in the world (the pool lists spots, some of them empty)
        let me = self.pose.xyz;
        let mut beds: Vec<[i32; 3]> = Vec::new();
        for b in &base.beds {
            for dy in [0, -1, 1] {
                if self
                    .world
                    .block_name(b[0], b[1] + dy, b[2])
                    .is_some_and(|n| n.ends_with("_bed"))
                {
                    beds.push([b[0], b[1] + dy, b[2]]);
                    break;
                }
            }
        }
        if beds.is_empty() {
            // not loaded yet (walk to the first spot) or none there
            let b = base.beds[0];
            if self.world.chunks.contains_key(&(b[0] >> 4, b[2] >> 4)) {
                finish(self, "no bed block at the project's bed spots");
                return Ok(false);
            }
            self.walk_or_climb(tx_wire, (b[0], b[1], b[2]), true)
                .await?;
            return Ok(true);
        }
        // from the eye to the bed's centre, as the walk's goal and the server's reach measure it
        let d = |c: &[i32; 3]| {
            (f64::from(c[0]) + 0.5 - me[0]).powi(2)
                + (f64::from(c[1]) + 0.3 - (me[1] + 1.62)).powi(2)
                + (f64::from(c[2]) + 0.5 - me[2]).powi(2)
        };
        beds.sort_by(|a, b| d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal));
        let bed = beds[0];
        if d(&bed) > 3.9 * 3.9 {
            self.walk_or_climb(tx_wire, (bed[0], bed[1], bed[2]), true)
                .await?;
            if self.no_way_to_bed() {
                finish(self, "no way there");
            }
            return Ok(true);
        }
        self.stepper.clear_path();
        if st.clicks >= 3 {
            finish(self, "clicked");
            return Ok(false);
        }
        if st.last_click == 0 || now >= st.last_click + 20 {
            let (yaw, pitch) = look_at(
                me[0],
                me[1] + 1.62,
                me[2],
                f64::from(bed[0]) + 0.5,
                f64::from(bed[1]) + 0.5,
                f64::from(bed[2]) + 0.5,
            );
            self.pose.angles = [yaw, pitch];
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_USE_ITEM_ON,
                    &encode_use_item_on(
                        0,
                        bed[0],
                        bed[1],
                        bed[2],
                        Direction::Up,
                        [0.5, 0.5, 0.5],
                        false,
                        false,
                        self.block_seq,
                    ),
                )
                .await?;
            if let Some(s) = &mut self.spawn_bed {
                s.clicks += 1;
                s.last_click = now;
            }
            crate::ledger::emit(
                json!({"event":"spawn_bed","worker":self.name,"click":st.clicks + 1,"bed":bed}),
            );
        }
        Ok(true)
    }

    /// The time of day in ticks (0 sunrise, 12000 sunset), None before the first time packet.
    fn time_of_day(&self) -> Option<i64> {
        self.clock
            .map(|(t, at)| (t + self.tick_num.saturating_sub(at) as i64).rem_euclid(24000))
    }

    /// At night go to a base bed and lie in it: the server skips the night when a player sleeps (the world's
    /// sleeping percentage here is 0), and the night's skeletons, zombies and creepers killed a bot every two
    /// minutes of a 2-bot trench run. True while the bot is on its way, clicking or lying.
    async fn step_sleep(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some(tod) = self.time_of_day() else {
            return Ok(false);
        };
        let night = (12700..23300).contains(&tod);
        if !night {
            self.sleep_until = 0;
            return Ok(false);
        }
        let Some((base, sleep_on)) = self.base.as_ref().map(|b| (b.1.clone(), b.1.sleep)) else {
            return Ok(false);
        };
        if !sleep_on || base.beds.is_empty() {
            return Ok(false);
        }
        let night_no = (self.clock.map_or(0, |(t, _)| t)) / 24000;
        if self.sleep_tries.1 != night_no {
            self.sleep_tries = (0, night_no);
            self.sleep_beds = (Vec::new(), None);
        }
        if self.tick_num < self.sleep_until {
            self.stepper.clear_path();
            return Ok(true);
        }
        // three minutes of walking and trying a night is enough: the bot works on (all four bots of a
        // 4-bot run stood at the base for nine minutes, 3.6 blocks from the beds)
        if self.sleep_since.0 != night_no {
            self.sleep_since = (night_no, self.tick_num);
        }
        if self.tick_num >= self.sleep_since.1 + 3600 {
            return Ok(false);
        }
        // eight beds tried tonight with no luck (monsters near, all taken): the night is worked through
        if self.sleep_tries.0 >= 8 {
            return Ok(false);
        }
        let me = self.pose.xyz;
        let mut beds: Vec<[i32; 3]> = Vec::new();
        for b in &base.beds {
            for dy in [0, -1, 1] {
                if self
                    .world
                    .block_name(b[0], b[1] + dy, b[2])
                    .is_some_and(|n| n.ends_with("_bed"))
                {
                    beds.push([b[0], b[1] + dy, b[2]]);
                    break;
                }
            }
        }
        if beds.is_empty() {
            return Ok(false);
        }
        // from the eye to the bed's centre, as the walk's goal and the server's reach measure it
        let d = |c: &[i32; 3]| {
            (f64::from(c[0]) + 0.5 - me[0]).powi(2)
                + (f64::from(c[1]) + 0.3 - (me[1] + 1.62)).powi(2)
                + (f64::from(c[2]) + 0.5 - me[2]).powi(2)
        };
        beds.sort_by(|a, b| d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal));
        // each failed try moves on to the next bed, and it stays with that one until it has tried it (the second
        // nearest changed with every step: a bot paced between two beds for two minutes)
        if beds.iter().all(|b| self.sleep_beds.0.contains(b)) {
            self.sleep_beds.0.clear();
        }
        let bed = next_bed(&beds, &self.sleep_beds.0, self.sleep_beds.1);
        self.sleep_beds.1 = Some(bed);
        if d(&bed) > 3.9 * 3.9 {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            self.walk_or_climb(tx_wire, (bed[0], bed[1], bed[2]), true)
                .await?;
            if self.no_way_to_bed() {
                self.sleep_tries.0 = 8;
                crate::ledger::emit(
                    json!({"event":"sleep","worker":self.name,"bed":bed,"why":"no way there","pos":self.pose.xyz}),
                );
            }
            return Ok(true);
        }
        self.stepper.clear_path();
        let (yaw, pitch) = look_at(
            me[0],
            me[1] + 1.62,
            me[2],
            f64::from(bed[0]) + 0.5,
            f64::from(bed[1]) + 0.5,
            f64::from(bed[2]) + 0.5,
        );
        self.pose.angles = [yaw, pitch];
        self.block_seq += 1;
        tx_wire
            .send(
                SB_USE_ITEM_ON,
                &encode_use_item_on(
                    0,
                    bed[0],
                    bed[1],
                    bed[2],
                    Direction::Up,
                    [0.5, 0.5, 0.5],
                    false,
                    false,
                    self.block_seq,
                ),
            )
            .await?;
        self.sleep_tries.0 += 1;
        self.sleep_beds.0.push(bed);
        self.sleep_beds.1 = None;
        self.sleep_until = self.tick_num + 60;
        crate::ledger::emit(
            json!({"event":"sleep","worker":self.name,"bed":bed,"try":self.sleep_tries.0,"tod":tod}),
        );
        Ok(true)
    }

    fn start_trip(&mut self, reason: String) {
        self.world.roof = None;
        crate::ledger::emit(
            json!({"event":"trip_start","worker":self.name,"reason":reason,"free":self.inv.free_player_slots(),"food":self.food}),
        );
        self.stepper.clear_path();
        self.path_target = None;
        self.trip = Some(Trip {
            started: self.tick_num,
            reason,
            ..Trip::default()
        });
    }

    async fn end_trip(&mut self, tx_wire: &mut WireWriter, why: &str) -> Result<()> {
        // (leave to dig out through a build was for the way: the section held meanwhile goes on without it)
        self.world.let_out = false;
        self.close_container_if_open(tx_wire).await?;
        let Some(trip) = self.trip.take() else {
            return Ok(());
        };
        let base = self.base.as_ref().map(|b| b.1.clone());
        // what it carries now of each wanted and kept kind (the clicks include ones another bot beat it to)
        let have: Vec<(String, u32)> = base
            .iter()
            .flat_map(|b| b.want.iter().chain(b.keep.iter()))
            .map(|(k, _)| (k.clone(), self.inv.count_kind(k)))
            .collect();
        let mut unmet = Vec::new();
        if let Some(base) = base {
            // the dump chests are full: no dump trip for 10 minutes
            // (or as good as full: 50 s of clicks freed two slots, or five, and the bot went again and again)
            let stuffed = trip.dumped > 0
                && self.inv.free_player_slots() <= 8
                && self.inv.has_trip_dumpable(&self.trip_keep(&base));
            if stuffed || self.trip_dump_due(&base, false) {
                self.trip_unmet_until
                    .insert("dump".to_owned(), self.tick_num + 12_000);
                unmet.push("dump".to_owned());
            }
            // the next look a minute later, then 2, 4, 8, 10: 47 of 64 bots came to a chest that was still being
            // filled, and dug stone by hand for the 10 minutes until the next look
            let short = self.trip_kinds(&base, false, false);
            let (until, now) = (&self.trip_unmet_until, self.tick_num);
            self.trip_unmet_wait
                .retain(|k, _| short.contains(k) || until.get(k).is_some_and(|t| *t > now));
            for k in short {
                let wait = self
                    .trip_unmet_wait
                    .get(&k)
                    .map_or(1200, |w| (w * 2).min(12_000));
                self.trip_unmet_wait.insert(k.clone(), wait);
                self.trip_unmet_until
                    .insert(k.clone(), self.tick_num + wait);
                unmet.push(k);
            }
        }
        crate::ledger::emit(
            json!({"event":"trip_end","worker":self.name,"why":why,"reason":trip.reason,"secs":(self.tick_num - trip.started) / 20,
                   "clicks":trip.took,"dumped":trip.dumped,"unmet":unmet,"free":self.inv.free_player_slots(),"have":have}),
        );
        if !unmet.is_empty() {
            self.emit(BotEvent::Log(format!(
                "Base trip ({why}): still short of {}",
                unmet.join(", ")
            )));
        }
        self.stepper.clear_path();
        self.path_target = None;
        Ok(())
    }

    /// The containers (chest, trapped chest, barrel, shulker box) of one source: its chests and every
    /// container inside its areas, nearest first. None while an area is not loaded yet.
    fn trip_containers(&self, src: &(Vec<[i32; 3]>, Vec<Box3>)) -> Option<Vec<[i32; 3]>> {
        let mut out: Vec<[i32; 3]> = src.0.clone();
        for b in &src.1 {
            if !self.world.is_box_loaded(b) {
                return None;
            }
            for x in b.x..=b.east {
                for y in b.y..=b.top {
                    for z in b.z..=b.south {
                        let is_container = self.world.block_name(x, y, z).is_some_and(|n| {
                            matches!(n, "chest" | "trapped_chest" | "barrel")
                                || n.ends_with("shulker_box")
                        });
                        if is_container && !out.contains(&[x, y, z]) {
                            out.push([x, y, z]);
                        }
                    }
                }
            }
        }
        let me = self.pose.xyz;
        // the ones under a solid block last: they do not open, and each costs 20 s to find out
        let covered = |c: &[i32; 3]| {
            self.world.is_solid(c[0], c[1] + 1, c[2])
                && self
                    .world
                    .block_name(c[0], c[1], c[2])
                    .is_some_and(|n| n.ends_with("chest"))
                && !self
                    .world
                    .block_name(c[0], c[1] + 1, c[2])
                    .is_some_and(|n| n.ends_with("chest"))
        };
        out.sort_by(|a, b| {
            let d = |c: &[i32; 3]| {
                (f64::from(c[0]) - me[0]).powi(2)
                    + (f64::from(c[1]) - me[1]).powi(2)
                    + (f64::from(c[2]) - me[2]).powi(2)
            };
            covered(a)
                .cmp(&covered(b))
                .then(d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal))
        });
        Some(out)
    }

    /// One tick of a base trip: dump into the dump chests, take tools and food from the tool chests and
    /// supply areas (the best tier there is), then keep blocks from the scaffold chests.
    async fn step_trip(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            self.trip = None;
            return Ok(());
        };
        let now = self.tick_num;
        let (stage, started) = {
            let t = self.trip.as_ref().unwrap();
            (t.stage, t.started)
        };
        if now >= started + 6000 {
            return self.end_trip(tx_wire, "timeout").await;
        }
        // the job is over and it is still down in the pit: a pillar up would stay there for good
        if !self.server_has_active_jobs
            && self.seen_active_job
            && self.active_lease.is_none()
            && self.active_suite.is_none()
            && now % 5 == 0
            && self.shut_in()
        {
            return self.end_trip(tx_wire, "job over").await;
        }
        if self.step_way_out(tx_wire).await? {
            self.trip.as_mut().unwrap().chest_since = 0;
            return Ok(());
        }
        if stage > 0
            && self
                .trip
                .as_ref()
                .is_some_and(|t| t.only == Some(TripPart::Dump))
        {
            return self.end_trip(tx_wire, "done").await;
        }
        let keep = self.trip_keep(&base);
        // what this stage still has to do, and from where
        let (kinds, src): (Vec<String>, (Vec<[i32; 3]>, Vec<Box3>)) = match stage {
            0 => {
                if !self.trip_dump_due(&base, true) {
                    (Vec::new(), (Vec::new(), Vec::new()))
                } else {
                    (vec!["dump".to_owned()], base.dump.clone())
                }
            }
            1 => (self.trip_kinds(&base, true, false), base.tools.clone()),
            2 => {
                let mut src = base.scaffold.clone();
                src.0.extend(base.tools.0.iter().copied());
                src.1.extend(base.tools.1.iter().copied());
                (self.trip_kinds(&base, true, true), src)
            }
            _ => return self.end_trip(tx_wire, "done").await,
        };
        let next_stage = |t: &mut Trip| {
            t.stage += 1;
            t.chests = None;
            t.idx = 0;
            t.chest_since = 0;
        };
        if kinds.is_empty() || (src.0.is_empty() && src.1.is_empty()) {
            self.close_container_if_open(tx_wire).await?;
            next_stage(self.trip.as_mut().unwrap());
            return Ok(());
        }
        if self.trip.as_ref().unwrap().chests.is_none() {
            match self.trip_containers(&src) {
                Some(c) => self.trip.as_mut().unwrap().chests = Some(c),
                None => {
                    // walk to the area until it is loaded
                    let b = src
                        .1
                        .iter()
                        .find(|b| !self.world.is_box_loaded(b))
                        .copied()
                        .unwrap_or(src.1[0]);
                    let at = ((b.x + b.east) / 2, b.top + 1, (b.z + b.south) / 2);
                    self.walk_or_climb(tx_wire, at, false).await?;
                    return Ok(());
                }
            }
        }
        let (chest, since) = {
            let t = self.trip.as_mut().unwrap();
            let chests = t.chests.as_ref().unwrap();
            if t.idx >= chests.len() {
                next_stage(t);
                return self.close_container_if_open(tx_wire).await;
            }
            if t.chest_since == 0 {
                t.chest_since = now;
            }
            (chests[t.idx], t.chest_since)
        };
        let next_chest = |t: &mut Trip| {
            t.idx += 1;
            t.chest_since = 0;
            t.same_slot = (-1, 0);
        };
        // a chest it cannot get to or open in 20 s is passed over
        if now >= since + 400 {
            self.close_container_if_open(tx_wire).await?;
            self.lease_chest_open_tick = 0;
            next_chest(self.trip.as_mut().unwrap());
            return Ok(());
        }
        if !self.ensure_chest_open(tx_wire, chest).await? {
            let d = [0, 1, 2].map(|i| {
                f64::from(chest[i]) + 0.5 - self.pose.xyz[i] - if i == 1 { 1.62 } else { 0.0 }
            });
            // (or right over it: in a hole under the floor it waited 20 s at each of the chests above its head)
            let far = d[0].hypot(d[2]) > 3.0 || d[0].hypot(d[1]).hypot(d[2]) > 3.9;
            if now > since + 100 && far && !self.stepper.has_path() {
                // no way there on foot (down in the pit it was digging or filling, or the build closed round it)
                self.world.let_out = now > since + 160;
                self.unstick_toward(tx_wire, chest, true, false).await?;
            }
            return Ok(());
        }
        if now < self.trip.as_ref().unwrap().click_cd {
            return Ok(());
        }
        if self.server_quiet() {
            // (a click without an answer counts toward 'no room in this chest')
            self.trip.as_mut().unwrap().chest_since += 1;
            return Ok(());
        }
        let carried = self.inv.count_player_items();
        if let Some((before, at)) = self.trip.as_ref().unwrap().carried_at_click {
            if carried == before && now < at + 10 {
                return Ok(());
            }
            self.trip.as_mut().unwrap().carried_at_click = None;
        }
        let pick = if stage == 0 {
            self.inv.trip_dump_slot(&keep)
        } else {
            self.inv.best_container_take(&kinds)
        };
        let Some((cid, sid, slot, name)) = pick else {
            self.close_container_if_open(tx_wire).await?;
            self.lease_chest_open_tick = 0;
            next_chest(self.trip.as_mut().unwrap());
            return Ok(());
        };
        let t = self.trip.as_mut().unwrap();
        // the same slot clicked 5 times did not move (no room): next chest
        t.same_slot = if t.same_slot.0 == slot {
            (slot, t.same_slot.1 + 1)
        } else {
            (slot, 1)
        };
        if t.same_slot.1 >= 5 {
            next_chest(t);
            self.lease_chest_open_tick = 0;
            return self.close_container_if_open(tx_wire).await;
        }
        t.click_cd = now + 3;
        t.carried_at_click = Some((carried, now));
        if std::env::var_os("MANHATTAN_TRIP_TRACE").is_some() || stage > 0 {
            let counts: Vec<(String, u32)> = kinds
                .iter()
                .map(|k| (k.clone(), self.inv.count_kind(k)))
                .collect();
            crate::ledger::emit(
                json!({"event":"trip_click","worker":self.name,"stage":stage,"item":name,"slot":slot,"chest":chest,
                       "counts":counts,"carried":carried,"state":sid}),
            );
        }
        if stage == 0 {
            t.dumped += 1;
        } else {
            t.took.push(name.to_owned());
        }
        // full, and the dump chests took nothing: junk goes into the chest in the tool's place
        let swap = (stage > 0)
            .then(|| self.inv.trip_swap_slot(&keep))
            .flatten();
        let click = match swap {
            Some(hb) => encode_container_swap(cid as i32, sid, slot, hb),
            None => encode_container_quick_move(cid as i32, sid, slot),
        };
        tx_wire.send(SB_CONTAINER_CLICK, &click).await?;
        Ok(())
    }

    /// Lets go of a drawn bow (the arrow flies wherever the bot looks).
    async fn release_bow(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let shield = std::mem::take(&mut self.shield_up);
        if self.bow_draw.take().is_some() || shield {
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_PLAYER_ACTION,
                    &encode_player_action(
                        PlayerActionKind::ReleaseUseItem,
                        0,
                        0,
                        0,
                        Direction::Down,
                        self.block_seq,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    /// Shield up between two hits (it takes 5 ticks to cover, a hit needs 13), into the other hand first.
    async fn raise_shield(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.shield_up || self.bow_draw.is_some() || !use_shield() {
            return Ok(());
        }
        if !self.inv.shield_ready() {
            let Some(slot) = self.inv.shield_to_equip() else {
                return Ok(());
            };
            tx_wire
                .send(
                    SB_CONTAINER_CLICK,
                    &encode_swap_to_hotbar(self.inv.state_id, slot as i16, 40),
                )
                .await?;
            self.inv.slots.swap(slot, 45);
            return Ok(());
        }
        self.block_seq += 1;
        tx_wire
            .send(
                SB_USE_ITEM,
                &encode_use_item(1, self.block_seq, self.pose.angles[0], self.pose.angles[1]),
            )
            .await?;
        self.shield_up = true;
        Ok(())
    }

    /// Shoots at a mob it cannot reach: draws, aims for the arrow's drop each tick, lets go at full draw.
    async fn shoot_bow(&mut self, tx_wire: &mut WireWriter, mob: &TrackedEntity) -> Result<()> {
        self.stepper.clear_path();
        self.path_target = None;
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let (tx, ty, tz) = (mob.xyz[0], mob.xyz[1] + 1.0, mob.xyz[2]);
        let horiz = (tx - ex).hypot(tz - ez);
        let (yaw, direct) = look_at(ex, ey, ez, tx, ty, tz);
        let pitch = bow_pitch(horiz, ty - (ey - 0.1)).unwrap_or(direct);
        self.pose.angles = [yaw, pitch];
        match self.bow_draw {
            Some((id, t0)) if id == mob.id => {
                // hold the shot while another bot stands in the line of fire
                let target = [tx, ty, tz];
                let blocked = bot_positions().lock().is_ok_and(|m| {
                    m.iter().any(|(n, p)| {
                        *n != self.name
                            && near_segment([ex, ey, ez], target, [p[0], p[1] + 0.9, p[2]], 1.3)
                    })
                });
                if self.tick_num >= t0 + 22 && !blocked {
                    self.release_bow(tx_wire).await?;
                    self.shots_since_hit += 1;
                    crate::ledger::emit(
                        json!({"event":"bow_shot","worker":self.name,"mob":mob.name,"dist":horiz,"dy":ty - ey,"pitch":pitch}),
                    );
                }
            }
            _ => {
                self.release_bow(tx_wire).await?;
                let Some(bow) = self.inv.find_item_named("bow") else {
                    return Ok(());
                };
                self.select_slot_choice(tx_wire, bow).await?;
                self.block_seq += 1;
                tx_wire
                    .send(SB_USE_ITEM, &encode_use_item(0, self.block_seq, yaw, pitch))
                    .await?;
                self.bow_draw = Some((mob.id, self.tick_num));
            }
        }
        Ok(())
    }

    async fn step_defend_mob(
        &mut self,
        tx_wire: &mut WireWriter,
        mut mob: TrackedEntity,
    ) -> Result<()> {
        // Several slow walkers at once: finish the one that is being fought while it is in reach (the nearest changes
        // every few ticks, and the hits went to all five of them), and step back while the weapon recharges. A bot
        // without armor that stood still among five husks sometimes died (defend_work).
        let walkers: Vec<TrackedEntity> = self
            .entities
            .hostiles_near(self.pose.xyz, 6.0)
            .into_iter()
            .filter(|e| matches!(e.name, "zombie" | "husk" | "zombie_villager" | "drowned"))
            .cloned()
            .collect();
        let crowd = walkers.len() >= 2 && walkers.iter().any(|e| e.id == mob.id);
        if crowd {
            let eye = [self.pose.xyz[0], self.pose.xyz[1] + 0.72, self.pose.xyz[2]];
            if let Some(same) = self
                .fight
                .and_then(|f| walkers.iter().find(|e| e.id == f.0))
            {
                if (0..3)
                    .map(|i| (same.xyz[i] - eye[i]).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    <= 3.0
                {
                    mob = same.clone();
                }
            }
        }
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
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
        let now = self.tick_num;
        // which mob, since when, and whether the bot still gets closer to it
        match &mut self.fight {
            Some(f) if f.0 == mob.id => {
                if dist < f.2 - 0.5 || dist <= 3.15 {
                    f.2 = f.2.min(dist);
                    f.3 = now;
                }
            }
            _ => {
                // (the shield stays up: in a crowd the target changes all the time, and it takes 5 ticks to cover)
                if self.bow_draw.is_some() {
                    self.release_bow(tx_wire).await?;
                }
                self.shots_since_hit = 0;
                self.fight = Some((mob.id, now, dist, now));
                crate::ledger::emit(
                    json!({"event":"fight","worker":self.name,"mob":mob.name,"dist":dist,"dy":mob.xyz[1] - self.pose.xyz[1],
                           "hurt_by":self.hurt_by.is_some_and(|(i, _)| i == mob.id)}),
                );
            }
        }
        let (_, since, _, closer) = self.fight.unwrap_or((mob.id, now, dist, now));
        if self.active_suite.is_none() && dist > 3.15 {
            let shot = clear_shot(&self.world, [ex, ey, ez], [tx, mob.xyz[1] + 1.0, tz]);
            let bow =
                self.inv.count_item_named("bow") > 0 && self.inv.count_item_named("arrow") > 0;
            let missing = self.shots_since_hit >= 6;
            // out of reach and no longer getting closer (on the rim above, across water), or far: shoot,
            // unless 6 arrows in a row missed it (into an edge the straight line clears)
            let held = self
                .bow_draw
                .is_some_and(|(id, t0)| id == mob.id && now > t0 + 62);
            if held {
                // another bot has stood in the line of fire for 2 s: up to the mob instead, 5 s at most
                self.bow_off_until = now + 100;
                if let Some(f) = &mut self.fight {
                    f.3 = now;
                }
            }
            let bow = bow && now >= self.bow_off_until;
            let closer = if held { now } else { closer };
            if bow
                && shot
                && !missing
                && mob.name != "creeper"
                && now < since + 1200
                && (dist > 8.0 || now >= closer + 40)
            {
                return self.shoot_bow(tx_wire, &mob).await;
            }
            // neither: leave it and go back to work, rather than stand under its arrows
            if now >= closer + 100 || now >= since + 1200 || (missing && now >= closer + 40) {
                self.mob_skip.insert(mob.id, now + 600);
                self.fight = None;
                self.end_bout("gave_up");
                self.release_bow(tx_wire).await?;
                crate::ledger::emit(
                    json!({"event":"mob_unreachable","worker":self.name,"mob":mob.name,"dist":dist,"shot":shot,"bow":bow,"missed":self.shots_since_hit,
                           "secs":(now - since) / 20}),
                );
                return Ok(());
            }
        }
        // (down for a hit, for a walk and against nobody near)
        let guard =
            use_shield() && (self.inv.shield_ready() || self.inv.shield_to_equip().is_some());
        let hit_due = dist <= 3.15 && now >= self.lease_attack_tick + 13;
        // (whoever stands next to the bot hits it: no step then, the shield stays up)
        let close = guard
            && mob.name != "creeper"
            && self.entities.nearest_hostile(self.pose.xyz, 3.5).is_some();
        if close {
            self.stepper.clear_path();
        }
        if self.bow_draw.is_some() || hit_due || self.stepper.has_path() || dist > 6.0 {
            self.release_bow(tx_wire).await?;
        }
        if let Some(weapon) = self.inv.best_weapon() {
            self.select_slot_choice(tx_wire, weapon).await?;
        }
        let (yaw, pitch) = look_at(ex, ey, ez, tx, ty, tz);
        self.pose.angles = [yaw, pitch];

        let (last_atk, kiting_until) = self
            .active_suite
            .as_ref()
            .map_or((self.lease_attack_tick, self.kite_until), |s| {
                (s.last_attack_tick, s.kiting_until_tick)
            });

        // (also with a shield: standing its ground behind it cost 15 bots in 60 mob cases, stepping back 3. The shield is
        // down for every hit, and takes 5 ticks to cover again)
        if mob.name == "creeper" && self.tick_num < kiting_until {
            let away = (
                self.pose.xyz[0].floor() as i32 - dx.signum() as i32 * 4,
                self.pose.xyz[1].floor() as i32,
                self.pose.xyz[2].floor() as i32 - dz.signum() as i32 * 4,
            );
            let goal = nearest_standable(&self.world, away);
            let _ = self.walk_toward_exact(goal);
            return Ok(());
        }

        // hit whatever comes into reach (3 to the box, 0.3 before its middle), on the way back too, and never walk into
        // the group: they come by themselves. Only one that has not come closer for 3 s is gone after.
        if crowd && (dist <= 3.25 || now < closer + 60) {
            if dist <= if guard { 3.15 } else { 3.25 } && self.tick_num >= last_atk + 13 {
                tx_wire.send(SB_ATTACK, &encode_attack(mob.id)).await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.lease_attack_tick = self.tick_num;
                if let Some(s) = &mut self.active_suite {
                    s.last_attack_tick = self.tick_num;
                }
            }
            // (a husk hits from about 1.5 away)
            let too_close = walkers
                .iter()
                .any(|e| (e.xyz[0] - ex).hypot(e.xyz[2] - ez) < 2.8);
            if guard {
                // behind a shield it stands its ground
                if self.tick_num > self.lease_attack_tick && dist <= 6.0 {
                    self.stepper.clear_path();
                    self.raise_shield(tx_wire).await?;
                }
            } else if too_close && (!self.stepper.has_path() || self.tick_num % 5 == 0) {
                if let Some(way) = way_back(&self.world, &self.pose, &walkers) {
                    self.stepper.set_path(way);
                    self.path_target = None;
                }
            }
            return Ok(());
        }
        if dist <= 3.15 {
            if self.tick_num >= last_atk + 13 {
                tx_wire.send(SB_ATTACK, &encode_attack(mob.id)).await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.lease_attack_tick = self.tick_num;
                if mob.name == "creeper" {
                    self.kite_until = self.tick_num + 10;
                }
                if let Some(s) = &mut self.active_suite {
                    s.last_attack_tick = self.tick_num;
                    if mob.name == "creeper" {
                        s.kiting_until_tick = self.tick_num + 10;
                    }
                }
            }
            if mob.name != "creeper" && dist > 2.2 && !close {
                let goal = nearest_standable(
                    &self.world,
                    (
                        tx.floor() as i32,
                        mob.xyz[1].floor() as i32,
                        tz.floor() as i32,
                    ),
                );
                let _ = self.walk_toward_exact(goal);
            } else {
                self.stepper.clear_path();
                if guard && self.tick_num > self.lease_attack_tick {
                    self.raise_shield(tx_wire).await?;
                }
            }
        } else {
            let mob_cell = (
                tx.floor() as i32,
                mob.xyz[1].floor() as i32,
                tz.floor() as i32,
            );
            if let Some(pt) = self.path_target {
                if (pt.0 - mob_cell.0).abs() + (pt.2 - mob_cell.2).abs() >= 2 {
                    self.path_target = None;
                }
            }
            let goal = nearest_standable(&self.world, mob_cell);
            if self.leads_into_cave(goal) {
                self.stepper.clear_path();
                if guard {
                    self.raise_shield(tx_wire).await?;
                }
            } else {
                let _ = self.walk_toward_exact(goal);
            }
        }
        Ok(())
    }

    /// The block under the feet can be dug, and the fall after it leaves 6 health or more.
    fn survives_dig_down(&self, here: (i32, i32, i32)) -> bool {
        let (x, y, z) = (here.0, here.1 - 1, here.2);
        let w = &self.world;
        if !w.is_solid(x, y, z) || w.is_unbreakable(x, y, z) || w.touches_fluid(x, y, z) {
            return false;
        }
        for drop in 1..=24 {
            if w.info(x, y - drop, z).is_none() || w.is_lava(x, y - drop, z) {
                return false;
            }
            if w.is_solid(x, y - drop, z) {
                return f64::from(drop - 3) <= f64::from(self.health) - 6.0;
            }
        }
        false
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

    /// With many bots: lets the path to a chest end in this bot's own cell of those within reach of it. All paths ended in
    /// the same one, and of 64 bots there up to 8 were crushed (the server hurts players with 24 others in their box).
    fn spread_at(&mut self, chest: (i32, i32, i32)) {
        let Some(&end) = self.stepper.waypoints.back() else {
            return;
        };
        if many_bots() {
            let more = way_to_own_place(
                &self.world,
                end,
                chest,
                self.name.bytes().fold(0usize, |h, b| {
                    h.wrapping_mul(31).wrapping_add(usize::from(b))
                }),
            );
            self.stepper.waypoints.extend(more);
        }
    }

    async fn ensure_chest_open(
        &mut self,
        tx_wire: &mut WireWriter,
        cpos: [i32; 3],
    ) -> Result<bool> {
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let cx = f64::from(cpos[0]) + 0.5;
        let cy = f64::from(cpos[1]) + 0.5;
        let cz = f64::from(cpos[2]) + 0.5;
        let d2 = (cx - ex).powi(2) + (cy - ey).powi(2) + (cz - ez).powi(2);
        if d2 > 3.9 * 3.9 {
            self.close_container_if_open(tx_wire).await?;
            let chest = (cpos[0], cpos[1], cpos[2]);
            let under_way = self.stepper.has_path() && self.path_target == Some(chest);
            self.walk_toward(chest);
            if !under_way {
                self.spread_at(chest);
            }
            return Ok(false);
        }
        if many_bots()
            && self.stepper.has_path()
            && self.path_target == Some((cpos[0], cpos[1], cpos[2]))
        {
            // on to its own place at the chest
            return Ok(false);
        }
        self.stepper.clear_path();
        if self.inv.open_container_id().is_some() {
            // open, but read it only once its contents are in
            return Ok(self.inv.open_container_loaded());
        }
        let last_open = self
            .active_suite
            .as_ref()
            .map_or(self.lease_chest_open_tick, |s| s.chest_open_sent_tick);
        if last_open == 0 || self.tick_num >= last_open + 15 {
            let (yaw, pitch) = look_at(ex, ey, ez, cx, cy + 0.3, cz);
            self.pose.angles = [yaw, pitch];
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_USE_ITEM_ON,
                    &encode_use_item_on(
                        0,
                        cpos[0],
                        cpos[1],
                        cpos[2],
                        Direction::Up,
                        [0.5, 1.0, 0.5],
                        false,
                        false,
                        self.block_seq,
                    ),
                )
                .await?;
            tx_wire.send(SB_PUNCH, &[]).await?;
            if let Some(s) = &mut self.active_suite {
                s.chest_open_sent_tick = self.tick_num;
            } else {
                self.lease_chest_open_tick = self.tick_num;
            }
        }
        Ok(false)
    }

    async fn step_suite(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let Some(front) = self
            .active_suite
            .as_ref()
            .and_then(|s| s.steps.front().cloned())
        else {
            self.finish_suite(tx_wire, true, "-").await?;
            return Ok(());
        };

        // 1. Drowning protection / escape interrupt.
        if self.drown_guard(tx_wire).await? {
            return Ok(());
        }
        let feet = self.pose.block_pos();

        // 2. Active eating loop.
        let (eating_until, eating_start_food, eating_cd, monitors) = {
            let s = self.active_suite.as_ref().unwrap();
            (
                s.eating_until_tick,
                s.eating_start_food,
                s.eating_cooldown_until,
                s.monitors.clone(),
            )
        };
        // the server ignored the use (the bot is not eating 8 ticks in; seen after a first bread under a strong
        // hunger effect, the bot then stood re-trying for the rest of the run): resend the held slot, try once
        // more, then leave eating for 30 s so the work goes on
        let not_started = eating_until > 0 && self.bite_refused(eating_start_food);
        if eating_until > 0 {
            let eating_until = self.bite_until(eating_until);
            if self.food > eating_start_food || self.tick_num >= eating_until || not_started {
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::ReleaseUseItem,
                            0,
                            0,
                            0,
                            Direction::Down,
                            self.block_seq,
                        ),
                    )
                    .await?;
                if not_started {
                    self.eat_fail = self.eat_fail.saturating_add(1);
                    self.held_slot = -1;
                } else if self.food > eating_start_food {
                    self.eat_fail = 0;
                }
                let cooldown = if self.eat_fail >= 2 { 600 } else { 4 };
                if self.eat_fail >= 2 {
                    self.eat_fail = 0;
                }
                if let Some(s) = &mut self.active_suite {
                    s.eating_until_tick = 0;
                    s.eating_cooldown_until = self.tick_num + cooldown;
                }
                if matches!(front, SuiteStep::Eat)
                    && (self.food > eating_start_food || self.food >= 20)
                {
                    // Fall through to finish Eat step below.
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        // 3. Urgent self-defense against close hostiles (< 5.5 blocks), then food monitor, then ranged defend monitor.
        if !matches!(front, SuiteStep::Defend { .. }) {
            if let Some(r) = monitors.defend_radius {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, r.min(5.5)) {
                    self.step_defend_mob(tx_wire, mob).await?;
                    return Ok(());
                }
            }
        }
        if let Some(eat_below) = monitors.eat_below {
            if self.food < eat_below
                && self.tick_num >= eating_cd
                && !matches!(
                    front,
                    SuiteStep::Eat | SuiteStep::Dump { .. } | SuiteStep::Take { .. }
                )
                && self.start_eating(tx_wire).await?
            {
                return Ok(());
            }
        }
        if !matches!(front, SuiteStep::Defend { .. }) {
            if let Some(r) = monitors.defend_radius {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, r) {
                    self.step_defend_mob(tx_wire, mob).await?;
                    return Ok(());
                }
            }
        }

        if self.tick_num % 200 == 0 {
            let s = self.active_suite.as_ref().unwrap();
            let step_kind = match &front {
                SuiteStep::ClearArea { .. } => "clear_area",
                SuiteStep::FillWater { .. } => "fill_water",
                SuiteStep::MineBlocks { .. } => "mine_blocks",
                SuiteStep::ClearTrees { .. } => "clear_trees",
                SuiteStep::SchemBuild { .. } => "schem_build",
                SuiteStep::Dump { .. } => "dump",
                SuiteStep::Take { .. } => "take",
                SuiteStep::Eat => "eat",
                SuiteStep::Defend { .. } => "defend",
                SuiteStep::Goto { .. } => "goto",
                SuiteStep::ClimbColumn { .. } => "climb_column",
                SuiteStep::Pickup => "pickup",
                SuiteStep::Wait { .. } => "wait",
            };
            crate::ledger::emit(json!({
                "event": "suite_progress",
                "worker": self.name,
                "caseId": s.case_id,
                "remaining": s.steps.len(),
                "step": step_kind,
                "pos": [self.pose.xyz[0].round(), self.pose.xyz[1].round(), self.pose.xyz[2].round()],
                "food": self.food,
                "health": self.health,
                "air": self.air_supply,
                "has_path": self.stepper.has_path(),
                "pending_break": self.pending_break.is_some(),
            }));
        }

        let mut advance = false;
        let mut fail_reason: Option<String> = None;

        match front {
            SuiteStep::Eat => {
                if self.food >= 20 || self.inv.find_food(self.health).is_none() {
                    advance = true;
                } else {
                    let _ = self.start_eating(tx_wire).await?;
                }
            }
            SuiteStep::Defend { radius } => {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, radius) {
                    if let Some(s) = &mut self.active_suite {
                        s.defend_clear_ticks = 0;
                    }
                    self.step_defend_mob(tx_wire, mob).await?;
                } else {
                    self.stepper.clear_path();
                    let clear_n = {
                        let s = self.active_suite.as_mut().unwrap();
                        s.defend_clear_ticks += 1;
                        s.defend_clear_ticks
                    };
                    if clear_n >= 6 {
                        advance = true;
                    }
                }
            }
            SuiteStep::Dump {
                chests,
                ignore_full,
            } => {
                let dump_start = {
                    let n = self.inv.count_dumpable();
                    *self
                        .active_suite
                        .as_mut()
                        .unwrap()
                        .dump_start_count
                        .get_or_insert(n)
                };
                if !self.inv.has_dumpable_player_items() {
                    self.close_container_if_open(tx_wire).await?;
                    advance = true;
                } else {
                    let cidx = self.active_suite.as_ref().unwrap().chest_idx;
                    if cidx >= chests.len() {
                        self.close_container_if_open(tx_wire).await?;
                        // like the client: chests that took some of it end the dump with a warning, a dump
                        // that fit nothing fails
                        if ignore_full || self.inv.count_dumpable() < dump_start {
                            advance = true;
                        } else {
                            fail_reason = Some("all dump chests are full".into());
                        }
                    } else if self.server_quiet() {
                        // no answer can come: not the chest's fault (a 4 s stall ended a dump as 'full')
                        let now = self.tick_num;
                        if let Some((_, since)) =
                            &mut self.active_suite.as_mut().unwrap().last_dump_slot
                        {
                            *since = now;
                        }
                    } else if self.ensure_chest_open(tx_wire, chests[cidx]).await? {
                        let cd = self
                            .active_suite
                            .as_ref()
                            .unwrap()
                            .chest_click_cooldown_until;
                        if self.tick_num >= cd {
                            if let Some((cid, sid, slot)) =
                                self.inv.find_dumpable_player_slot_in_container()
                            {
                                let stuck_same = {
                                    let s = self.active_suite.as_mut().unwrap();
                                    let since = match s.last_dump_slot {
                                        Some((prev_s, t)) if prev_s == slot => t,
                                        _ => self.tick_num,
                                    };
                                    s.last_dump_slot = Some((slot, since));
                                    // a click the server has not answered yet is no full chest: 15 ticks of lag
                                    // ended dumps with items left (dump_chest). Click again now and then.
                                    let first = since == self.tick_num;
                                    s.chest_click_cooldown_until =
                                        self.tick_num + if first { 3 } else { 10 };
                                    self.tick_num >= since + 100
                                };
                                if stuck_same {
                                    self.close_container_if_open(tx_wire).await?;
                                    if let Some(s) = &mut self.active_suite {
                                        s.chest_idx += 1;
                                        s.chest_open_sent_tick = 0;
                                        s.last_dump_slot = None;
                                    }
                                } else {
                                    tx_wire
                                        .send(
                                            SB_CONTAINER_CLICK,
                                            &encode_container_quick_move(cid as i32, sid, slot),
                                        )
                                        .await?;
                                }
                            } else {
                                self.close_container_if_open(tx_wire).await?;
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx += 1;
                                    s.chest_open_sent_tick = 0;
                                    s.last_dump_slot = None;
                                }
                            }
                        }
                    }
                }
            }
            SuiteStep::Take {
                chests,
                item,
                amount,
                upto,
            } => {
                let start_c = {
                    let s = self.active_suite.as_mut().unwrap();
                    *s.take_start_count
                        .get_or_insert_with(|| self.inv.count_item_named(&item))
                };
                let got = self.inv.count_item_named(&item).saturating_sub(start_c);
                if got >= amount {
                    self.take_click = None;
                    self.close_container_if_open(tx_wire).await?;
                    advance = true;
                } else {
                    let cidx = self.active_suite.as_ref().unwrap().chest_idx;
                    if cidx >= chests.len() {
                        self.close_container_if_open(tx_wire).await?;
                        if upto {
                            advance = true;
                        } else {
                            fail_reason = Some(format!("needed {amount} {item}, got {got}"));
                        }
                    } else if self.ensure_chest_open(tx_wire, chests[cidx]).await? {
                        let cd = self
                            .active_suite
                            .as_ref()
                            .unwrap()
                            .chest_click_cooldown_until;
                        if self.tick_num >= cd {
                            if let Some((cid, sid, slot, _cnt)) =
                                self.inv.find_container_item(&item)
                            {
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_click_cooldown_until = self.tick_num + 3;
                                }
                                self.take_click = Some((got, self.tick_num));
                                tx_wire
                                    .send(
                                        SB_CONTAINER_CLICK,
                                        &encode_container_quick_move(cid as i32, sid, slot),
                                    )
                                    .await?;
                            } else if self
                                .take_click
                                .is_some_and(|(had, at)| got == had && self.tick_num < at + 200)
                            {
                                // the slot is empty and the items are not here yet: two messages of the server, and a tick
                                // between them ended the step with 'got 0' and 64 torches on their way
                            } else {
                                self.take_click = None;
                                self.close_container_if_open(tx_wire).await?;
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx += 1;
                                    s.chest_open_sent_tick = 0;
                                }
                            }
                        }
                    }
                }
            }
            SuiteStep::ClearTrees { boxes } => {
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(target) = pick_tree_log_target(
                    &self.world,
                    &boxes,
                    &self.active_suite.as_ref().unwrap().skipped,
                    &self.pose,
                    self.chase.map(|c| c.0),
                ) {
                    match self.drive_break(tx_wire, target).await? {
                        DigResult::Breaking | DigResult::Done => self.last_dig_tick = self.tick_num,
                        DigResult::Wet => {}
                        DigResult::Unbreakable => {
                            self.log_skip(target, "unbreakable");
                            self.active_suite.as_mut().unwrap().skipped.insert(target);
                        }
                        DigResult::OutOfReach => {
                            let feet_before = self.pose.block_pos();
                            if self.chase_out_of_reach(tx_wire, target).await? {
                                self.log_skip(target, "out of reach");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                            // a block placed under the feet while chasing a high log is scaffolding: taken down
                            // when the trees are gone
                            let cell = (feet_before.0, feet_before.1, feet_before.2);
                            if self.world.is_solid(cell.0, cell.1, cell.2) {
                                let s = self.active_suite.as_mut().unwrap();
                                if !s.scaffolds_placed.contains(&cell) {
                                    s.scaffolds_placed.push(cell);
                                }
                            }
                        }
                    }
                } else if self.retry_skipped_once() {
                    // the logs given up on are tried once more, from where the bot is now
                } else {
                    // Tear down placed scaffolding top-down.
                    let next_scaf = {
                        let s = self.active_suite.as_ref().unwrap();
                        s.scaffolds_placed
                            .iter()
                            .copied()
                            .filter(|&(x, y, z)| self.world.is_solid(x, y, z))
                            .max_by_key(|&(x, y, z)| {
                                let d2 = ((x - feet.0).pow(2) + (z - feet.2).pow(2)) as i32;
                                (y, -d2)
                            })
                    };
                    if let Some(scaf) = next_scaf {
                        if let DigResult::OutOfReach = self.drive_break(tx_wire, scaf).await? {
                            self.walk_toward(scaf);
                        }
                    } else if self.tick_num >= self.settle_until_tick {
                        advance = true;
                    }
                }
            }
            SuiteStep::SchemBuild { blocks, fix_mode } => {
                let loaded = blocks.is_empty()
                    || blocks
                        .iter()
                        .all(|c| self.world.get_block(c.x, c.y, c.z).is_some());
                if !loaded {
                    if let Some(b0) = blocks.first() {
                        self.walk_toward((b0.x, b0.y, b0.z));
                    }
                } else {
                    let schem_set: HashSet<(i32, i32, i32)> =
                        blocks.iter().map(|c| (c.x, c.y, c.z)).collect();
                    let wrong_target = if fix_mode {
                        pick_schem_fix_target(&self.world, &blocks, &self.pose)
                    } else {
                        None
                    };
                    if let Some(wt) = wrong_target {
                        if let DigResult::OutOfReach = self.drive_break(tx_wire, wt).await? {
                            self.walk_toward(wt);
                        }
                    } else if let Some((cell, has_sup)) = pick_schem_place_target(
                        &self.world,
                        &blocks,
                        &self.inv,
                        &self.pose,
                        fix_mode,
                    ) {
                        let target = (cell.x, cell.y, cell.z);
                        if has_sup {
                            match self
                                .try_place_block_opts(tx_wire, target, Some(&cell.block), true)
                                .await?
                            {
                                PlaceOutcome::Placed => {
                                    self.settle_until_tick = self.tick_num + 1;
                                }
                                // on the finished roof over a gap in the wall, with no way down (combo_build stood
                                // there until the time ran out)
                                PlaceOutcome::TooFar if target.1 < feet.1 - 1 => {
                                    let _ = self.chase_out_of_reach(tx_wire, target).await?;
                                }
                                PlaceOutcome::TooFar => {
                                    let reached = self.walk_toward(target);
                                    let pcell = self.pillar_target_cell(feet.0, feet.2);
                                    if !reached && target.1 > pcell.1 + 3 {
                                        if !schem_set.contains(&pcell)
                                            && matches!(
                                                self.try_place_block(tx_wire, pcell, None).await?,
                                                PlaceOutcome::Placed
                                            )
                                        {
                                            self.active_suite
                                                .as_mut()
                                                .unwrap()
                                                .scaffolds_placed
                                                .push(pcell);
                                        }
                                    }
                                }
                                PlaceOutcome::NoSupport => {}
                                PlaceOutcome::NeedJumpWait => {
                                    if target.0 != feet.0 || target.2 != feet.2 {
                                        let step_away = (
                                            feet.0 + (feet.0 - target.0).signum(),
                                            feet.1,
                                            feet.2 + (feet.2 - target.2).signum(),
                                        );
                                        self.walk_toward_exact(nearest_standable(
                                            &self.world,
                                            step_away,
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        } else if let Some(scaf) =
                            pick_schem_scaffold_cell(&self.world, target, &schem_set)
                        {
                            match self.try_place_block(tx_wire, scaf, None).await? {
                                PlaceOutcome::Placed => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .scaffolds_placed
                                        .push(scaf);
                                    self.settle_until_tick = self.tick_num + 1;
                                }
                                PlaceOutcome::TooFar => {
                                    self.walk_toward(scaf);
                                }
                                _ => {}
                            }
                        } else {
                            let goal =
                                nearest_standable(&self.world, (target.0, target.1 - 1, target.2));
                            self.walk_toward_exact(goal);
                        }
                    } else {
                        // Clean up scaffolds that aren't part of the schematic.
                        let next_scaf = {
                            let s = self.active_suite.as_ref().unwrap();
                            s.scaffolds_placed
                                .iter()
                                .copied()
                                .filter(|&pos| not_as_planned(&self.world, &blocks, pos))
                                .max_by_key(|pos| pos.1)
                        };
                        if let Some(scaf) = next_scaf {
                            if schem_set.contains(&scaf)
                                && self.pending_break.as_ref().is_none_or(|pb| pb.pos != scaf)
                            {
                                let got = self
                                    .world
                                    .get_block(scaf.0, scaf.1, scaf.2)
                                    .map(|b| registry::block_info(b).name);
                                crate::ledger::emit(
                                    json!({"event":"wrong_block","worker":self.name,"target":scaf,"got":got,"pos":self.pose.xyz}),
                                );
                            }
                            if let DigResult::OutOfReach = self.drive_break(tx_wire, scaf).await? {
                                self.walk_toward(scaf);
                            }
                        } else if self.tick_num >= self.settle_until_tick
                            && self.pending_places.is_empty()
                        {
                            advance = true;
                        }
                    }
                }
            }
            SuiteStep::Wait { ticks } => {
                let s = self.active_suite.as_mut().unwrap();
                if s.wait_until_tick == 0 {
                    s.wait_until_tick = self.tick_num + ticks;
                } else if self.tick_num >= s.wait_until_tick {
                    advance = true;
                }
            }
            SuiteStep::ClimbColumn { x, z, target_y } => {
                let pos = self.pose.block_pos();
                let dx = (self.pose.xyz[0] - (f64::from(x) + 0.5)).abs();
                let dz = (self.pose.xyz[2] - (f64::from(z) + 0.5)).abs();
                if pos.1 >= target_y && (pos.0 - x).abs() <= 1 && (pos.2 - z).abs() <= 1 {
                    self.stepper.clear_path();
                    advance = true;
                } else if (pos.0 != x
                    || pos.2 != z
                    || (self.stepper.on_ground && (dx > 0.30 || dz > 0.30)))
                    && self.stepper.on_ground
                {
                    self.walk_toward_exact((x, pos.1, z));
                } else if self.tick_num >= self.active_suite.as_ref().unwrap().pillar_wait_until {
                    let cell = self.pillar_target_cell(x, z);
                    match self.try_place_block(tx_wire, cell, None).await? {
                        PlaceOutcome::Placed => {
                            if let Some(s) = &mut self.active_suite {
                                s.pillar_wait_until = self.tick_num + 3;
                            }
                        }
                        PlaceOutcome::NoBlocks => {
                            fail_reason = Some("out of blocks to pillar".into());
                        }
                        _ => {}
                    }
                }
            }
            SuiteStep::Goto {
                target,
                radius,
                ignore_y,
                allow_pillar,
                allow_bridge,
            } => {
                let dx = self.pose.xyz[0] - (f64::from(target[0]) + 0.5);
                let dz = self.pose.xyz[2] - (f64::from(target[2]) + 0.5);
                let dy = if ignore_y {
                    0.0
                } else {
                    self.pose.xyz[1] - f64::from(target[1])
                };
                let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                // arrived only when standing (or swimming): at the top of a pillar jump the bot is within the
                // radius for a few ticks and falls back 2 below the target (nav_climb 'player 2.2 blocks
                // from target')
                let standing = self.sent_flags.map_or(false, |f| f.0) || self.stepper.in_water;
                if dist <= radius
                    && (ignore_y || ((self.pose.xyz[1] - f64::from(target[1])).abs() <= 1.2 && standing))
                    // (at the edge of the circle a knock or a step back from a mob ended it outside, terrain_nav: walk
                    // on into it as long as the path goes on, two seconds at most)
                    && !(dist > radius * 0.5
                        && self.stepper.has_path()
                        && self.active_suite.as_ref().unwrap().arrived.is_none()
                        && {
                            let now = self.tick_num;
                            now < *self.active_suite.as_mut().unwrap().inside_since.get_or_insert(now) + 40
                        })
                {
                    self.stepper.clear_path();
                    self.set_sneak(tx_wire, false).await?;
                    // arrived once the server has worked off the steps up to here: seconds behind, it still had the
                    // bot 5 blocks short. It answers a sequence number on its tick, after the moves sent before it.
                    let now = self.tick_num;
                    match self.active_suite.as_ref().unwrap().arrived {
                        Some((seq, since)) => advance = self.acked_seq >= seq || now > since + 600,
                        None => {
                            self.block_seq += 1;
                            let f = self.pose.block_pos();
                            tx_wire
                                .send(
                                    SB_PLAYER_ACTION,
                                    &encode_player_action(
                                        PlayerActionKind::AbortDestroyBlock,
                                        f.0,
                                        f.1,
                                        f.2,
                                        Direction::Down,
                                        self.block_seq,
                                    ),
                                )
                                .await?;
                            self.active_suite.as_mut().unwrap().arrived =
                                Some((self.block_seq, now));
                        }
                    }
                } else {
                    self.active_suite.as_mut().unwrap().arrived = None;
                    let goal = (target[0], target[1], target[2]);
                    let water_wait = self.active_suite.as_ref().map_or(0, |s| s.water_wait_until);
                    let stalled = {
                        let tick = self.tick_num;
                        let on_way = self.stepper.has_path();
                        let s = self.active_suite.as_mut().unwrap();
                        // (a way round leads away from the goal first)
                        s.detour &= on_way;
                        if s.detour {
                            s.goto_best_tick = tick;
                        }
                        if dist < s.goto_best - 0.5 || s.goto_best_tick == 0 {
                            s.goto_best = dist.min(s.goto_best);
                            s.goto_best_tick = tick;
                        }
                        // 10 s without getting closer: the fallbacks for 20 s, then a path from wherever they
                        // got to (once stalled it never planned again)
                        tick.saturating_sub(s.goto_best_tick) % 600 > 200
                    };
                    self.expire_fallback_path();
                    if stalled && self.stepper.has_path() && self.path_target.is_some() {
                        // following a path that leads nowhere (a waterfall, a ledge the server will not
                        // let us onto): drop it and use the fallbacks until we get closer. A path the
                        // fallbacks set (path_target None: a step up, into a carved cell) is walked out.
                        self.stepper.clear_path();
                    }
                    let reached = if stalled {
                        false
                    } else {
                        self.walk_to(goal, ignore_y)
                    };
                    if self.tick_num % 50 == 0 || self.trace {
                        let f = self.pose.block_pos();
                        let mut around = Vec::new();
                        for dy in -1..=2 {
                            let row: String = [
                                (-1, -1),
                                (0, -1),
                                (1, -1),
                                (-1, 0),
                                (0, 0),
                                (1, 0),
                                (-1, 1),
                                (0, 1),
                                (1, 1),
                            ]
                            .iter()
                            .map(|d| {
                                if self.world.is_solid(f.0 + d.0, f.1 + dy, f.2 + d.1) {
                                    '#'
                                } else {
                                    '.'
                                }
                            })
                            .collect();
                            around.push(row);
                        }
                        crate::ledger::emit(json!({"event":"goto_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"dist":dist,"stalled":stalled,
                                "on_ground":self.stepper.on_ground,"vy":self.stepper.vy,"teleports":self.teleports,
                                "path_target":self.path_target.map(|t| [t.0,t.1,t.2]),"reached":reached,
                                "next":self.stepper.waypoints.iter().take(4).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                                "below":self.world.block_name(f.0, f.1 - 1, f.2),"at":self.world.block_name(f.0, f.1, f.2),
                                "ahead":self.stepper.waypoints.front().map(|w| [self.world.block_name(w.0, w.1 - 1, w.2), self.world.block_name(w.0, w.1, w.2), self.world.block_name(w.0, w.1 + 1, w.2)]),
                                "around_dy-1..2_rows_z-1..1_cols_x-1..1":around}));
                    }
                    if !reached
                        && !self.stepper.has_path()
                        && self.tick_num >= water_wait
                        && (stalled
                            || ignore_y
                                && self.level_target(target)[1] < self.grounded_block_pos().1)
                        && self.find_detour(goal, ignore_y)
                    {
                        self.set_sneak(tx_wire, false).await?;
                    } else if !reached && !self.stepper.has_path() && self.tick_num >= water_wait {
                        let toward = if ignore_y {
                            self.level_target(target)
                        } else {
                            target
                        };
                        self.unstick_toward(tx_wire, toward, allow_pillar, allow_bridge)
                            .await?;
                    } else {
                        self.set_sneak(tx_wire, false).await?;
                    }
                }
            }
            SuiteStep::ClearArea {
                boxes,
                excluded,
                kept,
                seal,
            } => {
                if self.world.kept_boxes.is_empty() {
                    self.world.kept_boxes = kept;
                }
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else {
                    let skipped = &self.active_suite.as_ref().unwrap().skipped;
                    // during a pillar jump keep the target the pillar is for: the jump moved the eye and the
                    // pick flipped between two rim blocks, each flip restarting the chase (clear_tall 10 high)
                    let pillar_for = self
                        .chase
                        .map(|c| c.0)
                        .filter(|t| {
                            let until = (self.pillar_jump_until + 20)
                                .max(self.pillar_next_until)
                                .max(self.bridge_step.map_or(0, |b| b.1));
                            self.tick_num < until && !skipped.contains(t)
                        })
                        .filter(|t| self.world.is_solid(t.0, t.1, t.2));
                    // a dig under way goes on: floating in water the bot's pick swapped between two blocks every tick, each
                    // swap began the dig anew, and neither was ever through (clear_wet, 10 minutes)
                    let under_way = self.pending_break.as_ref().filter(|pb| {
                        self.tick_num < pb.started_tick + pb.expected_ticks * 3 + 60
                            && self.world.is_solid(pb.pos.0, pb.pos.1, pb.pos.2)
                            && in_any_box(&boxes, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !in_any_box(&excluded, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !skipped.contains(&pb.pos)
                            && !self
                                .world
                                .touches_fluid_side_or_top(pb.pos.0, pb.pos.1, pb.pos.2)
                    });
                    let next_dry =
                        pillar_for
                            .or_else(|| under_way.map(|pb| pb.pos))
                            .or_else(|| {
                                pick_clear_target(
                                    &self.world,
                                    &boxes,
                                    &excluded,
                                    None,
                                    skipped,
                                    &self.pose,
                                    false,
                                    self.chase.map(|c| c.0),
                                    &|state| self.inv.held_is_best(state),
                                    self.tick_num >= self.layers_off_until,
                                )
                            });
                    if next_dry.is_some() {
                        let s = self.active_suite.as_mut().unwrap();
                        s.clear_empty_since = None;
                        s.clear_idle_since = None;
                    } else if !seal {
                        // whatever it waits for is not coming: say what it was and go on (nav_descend stood 6 minutes
                        // at the foot of the shaft it had dug)
                        let now = self.tick_num;
                        let since = *self
                            .active_suite
                            .as_mut()
                            .unwrap()
                            .clear_idle_since
                            .get_or_insert(now);
                        if now > since + 600 {
                            let falling: Vec<_> = self
                                .entities
                                .by_id
                                .iter()
                                .filter(|(_, e)| e.name == "falling_block")
                                .map(|(i, e)| (*i, e.xyz))
                                .collect();
                            crate::ledger::emit(
                                json!({"event":"clear_waits","worker":self.name,"pos":self.pose.xyz,"tick":now,
                                "settle":self.settle_until_tick,"acked_seq":self.acked_seq,"block_seq":self.block_seq,"falling":falling,
                                "gone_ahead":self.gone_ahead.iter().map(|g| json!([g.pos, g.seq, g.sent_tick, g.acked])).collect::<Vec<_>>(),
                                "places":self.pending_places.iter().map(|p| json!([p.target, p.seq, p.sent_tick, p.ahead_of])).collect::<Vec<_>>()}),
                            );
                            self.settle_until_tick = now;
                            self.gone_ahead.clear();
                            self.pending_places.clear();
                            self.entities.by_id.retain(|_, e| e.name != "falling_block");
                            self.active_suite.as_mut().unwrap().clear_idle_since = None;
                        }
                    }
                    if let Some(target) = next_dry {
                        let result = self.drive_break(tx_wire, target).await?;
                        if self.tick_num % 100 == 0 {
                            crate::ledger::emit(json!({"event":"clear_work","worker":self.name,
                                    "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                    "target":[target.0,target.1,target.2],"block":self.world.block_name(target.0,target.1,target.2),
                                    "result":format!("{result:?}"),"pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                    "has_path":self.stepper.has_path(),"teleports":self.teleports,
                                    "chase":self.chase.map(|c| self.tick_num.saturating_sub(c.2)),
                                    "pb":self.pending_break.as_ref().map(|pb| json!({"pos":[pb.pos.0,pb.pos.1,pb.pos.2],
                                        "expected":pb.expected_ticks,"elapsed":self.tick_num.saturating_sub(pb.started_tick),
                                        "stop":pb.stop_sent,"retries":pb.retries})),
                                    "water":self.stepper.in_water,"ground":self.stepper.on_ground}));
                        }
                        match result {
                            DigResult::Breaking | DigResult::Done => {
                                self.last_dig_tick = self.tick_num
                            }
                            DigResult::Wet => {}
                            DigResult::Unbreakable => {
                                self.log_skip(target, "unbreakable");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                            DigResult::OutOfReach => {
                                if self.chase_out_of_reach(tx_wire, target).await? {
                                    self.log_skip(target, "out of reach");
                                    self.layers_off_until = self.tick_num + 600;
                                    self.active_suite.as_mut().unwrap().skipped.insert(target);
                                }
                            }
                        }
                    } else if seal {
                        let plug_cell = pick_seal_plug_cell(
                            &self.world,
                            &boxes,
                            &excluded,
                            &self.active_suite.as_ref().unwrap().plugged_fluids,
                            &self.pose,
                        );
                        if let Some(cell) = plug_cell {
                            match self.try_place_block(tx_wire, cell, None).await? {
                                PlaceOutcome::Placed => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .plugged_fluids
                                        .insert(cell);
                                    self.settle_until_tick = self.tick_num + 4;
                                }
                                PlaceOutcome::TooFar => {
                                    self.walk_toward(cell);
                                }
                                PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
                                PlaceOutcome::NoSupport | PlaceOutcome::NoBlocks => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .plugged_fluids
                                        .insert(cell);
                                }
                                // swimming in the cell to plug: out of it, there is no jump to wait for (a bot stood
                                // 15 minutes in the pool it was to seal)
                                PlaceOutcome::NeedJumpWait if self.stepper.in_water => {
                                    let b = &boxes[0];
                                    self.walk_toward((
                                        (b.x + b.east) / 2,
                                        b.y,
                                        (b.z + b.south) / 2,
                                    ));
                                }
                                PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
                            }
                        } else if self.tick_num >= self.settle_until_tick
                            && !self.entities.falling_block_near(self.pose.xyz, 48.0)
                            && {
                                // the same second look as below: this end is the one clear_area() takes. Lava near by
                                // takes 30 ticks a block, so the look is a longer one
                                let look = if lava_near(&self.world, &boxes) {
                                    100
                                } else {
                                    30
                                };
                                // (in the server's ticks: at 5 a second lava came in long after the bot's 100)
                                let (now, game) = (self.tick_num, self.game_time);
                                let s = self.active_suite.as_mut().unwrap();
                                if s.clear_empty_since.is_none() {
                                    s.clear_empty_game = game;
                                }
                                let since = *s.clear_empty_since.get_or_insert(now);
                                now >= since + look
                                    && (game >= s.clear_empty_game + look as i64
                                        || now >= since + 10 * look)
                            }
                            && !self.seal_again(&boxes, &excluded)
                            && !self.retry_skipped_once()
                        {
                            // Every reachable fluid cell beside the area is plugged: the blocks that were wet
                            // are dry now and the loop above mined them. A block still beside fluid could not
                            // be sealed (no block to seal with, no support): mining it would let the fluid in.
                            self.log_left_in_area(&boxes, &excluded);
                            advance = true;
                        }
                    } else if self.tick_num >= self.settle_until_tick
                        && !self.entities.falling_block_near(self.pose.xyz, 48.0)
                        && {
                            // look once more 30 ticks on: sand set falling by the last digs landed in the
                            // tunnel after the step ended (clear_tunnel, clear_falling: one sand block left)
                            let now = self.tick_num;
                            let s = self.active_suite.as_mut().unwrap();
                            let since = *s.clear_empty_since.get_or_insert(now);
                            now >= since + 30
                        }
                        && !self.retry_skipped_once()
                    {
                        // (sand still falling lands in the area after the step: clear_tunnel and
                        // clear_falling each left one sand block in full9)
                        if let Some(pb) = self.pending_break.take() {
                            self.maybe_abort_break(tx_wire, pb.pos).await?;
                        }
                        self.log_left_in_area(&boxes, &excluded);
                        advance = true;
                    }
                }
            }
            SuiteStep::FillWater {
                boxes,
                block,
                supply_chest,
            } => {
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(cell) =
                    pick_fill_fluid_cell(&self.world, &boxes, &self.pose, self.chase.map(|c| c.0))
                {
                    let outcome = self
                        .try_place_block(tx_wire, cell, block.as_deref())
                        .await?;
                    if self.tick_num % 100 == 0 {
                        let f = self.pose.block_pos();
                        let around: Vec<_> = [
                            (0, -1, 0),
                            (0, 0, 0),
                            (0, 1, 0),
                            (1, 0, 0),
                            (-1, 0, 0),
                            (0, 0, 1),
                            (0, 0, -1),
                            (1, -1, 0),
                            (-1, -1, 0),
                            (0, -1, 1),
                            (0, -1, -1),
                        ]
                        .iter()
                        .map(|d| {
                            format!(
                                "{},{},{}={}",
                                d.0,
                                d.1,
                                d.2,
                                self.world
                                    .block_name(f.0 + d.0, f.1 + d.1, f.2 + d.2)
                                    .unwrap_or("?")
                            )
                        })
                        .collect();
                        crate::ledger::emit(json!({"event":"fill_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "cell":[cell.0,cell.1,cell.2],"outcome":format!("{outcome:?}"),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                "on_ground":self.stepper.on_ground,"in_water":self.stepper.in_water,"teleports":self.teleports,
                                "vy":self.stepper.vy,"wp_ticks":self.stepper.wp_ticks,"stuck":self.stepper.stuck_ticks,
                                "clear_next":self.stepper.waypoints.front().map(|w| movement::aabb_clear(&self.world,
                                    self.pose.xyz[0] + (f64::from(w.0) + 0.5 - self.pose.xyz[0]).clamp(-0.2, 0.2),
                                    self.pose.xyz[1],
                                    self.pose.xyz[2] + (f64::from(w.2) + 0.5 - self.pose.xyz[2]).clamp(-0.2, 0.2))),
                                "dist_acc":self.dist_accum,
                                "next":self.stepper.waypoints.iter().take(4).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                                "around":around}));
                    }
                    match outcome {
                        PlaceOutcome::Placed => {
                            self.settle_until_tick = self.tick_num + 2;
                            self.chase = None;
                            self.active_suite.as_mut().unwrap().no_blocks_since = None;
                        }
                        PlaceOutcome::TooFar => {
                            let d = ((f64::from(cell.0) + 0.5 - self.pose.xyz[0]).powi(2)
                                + (f64::from(cell.1) + 0.5 - self.pose.xyz[1]).powi(2)
                                + (f64::from(cell.2) + 0.5 - self.pose.xyz[2]).powi(2))
                            .sqrt();
                            if self.stall_ticks(cell, d) > 600 {
                                // no closer in 30 s: let the picker choose afresh
                                self.chase = None;
                                self.stepper.clear_path();
                            } else {
                                self.walk_toward(cell);
                            }
                        }
                        PlaceOutcome::NoBlocks => {
                            if let Some(cpos) = supply_chest {
                                let item =
                                    block.clone().unwrap_or_else(|| "cobblestone".to_owned());
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx = 0;
                                    s.chest_open_sent_tick = 0;
                                    s.chest_click_cooldown_until = 0;
                                    s.take_start_count = None;
                                    s.steps.push_front(SuiteStep::Take {
                                        chests: vec![cpos],
                                        item,
                                        amount: 64,
                                        upto: true,
                                    });
                                }
                            } else {
                                // the last ones may come back: a slow server has not answered their placement
                                let now = self.tick_num;
                                let since = *self
                                    .active_suite
                                    .as_mut()
                                    .unwrap()
                                    .no_blocks_since
                                    .get_or_insert(now);
                                if now > since + 60 && !self.server_quiet() {
                                    fail_reason = Some("out of blocks for fill_water".into());
                                }
                            }
                        }
                        PlaceOutcome::Cooldown
                        | PlaceOutcome::NeedJumpWait
                        | PlaceOutcome::NoSupport => {}
                    }
                } else if self.tick_num >= self.settle_until_tick {
                    advance = true;
                }
            }
            SuiteStep::MineBlocks { boxes, names } => {
                // keep the target while it is there: two blockers in front of a hidden ore took turns
                // being the best (the bot shook between two spots), each turn restarted the chase's stall
                // count and the bot stood at the box's corner until the timeout (mine_ores)
                let kept = {
                    let s = self.active_suite.as_ref().unwrap();
                    s.mine_target.filter(|&t| {
                        !s.skipped.contains(&t)
                            && self.world.is_solid(t.0, t.1, t.2)
                            && is_exposed(&self.world, t.0, t.1, t.2)
                    })
                };
                // mine what is loaded first: a search box can be wider than the view distance
                let found = kept.or_else(|| {
                    pick_mine_target(
                        &self.world,
                        &boxes,
                        &names,
                        &self.active_suite.as_ref().unwrap().skipped,
                        &self.pose,
                        None, // (kept above)
                    )
                });
                self.active_suite.as_mut().unwrap().mine_target = found;
                let loaded = found.is_some() || boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(target) = found {
                    let result = self.drive_break(tx_wire, target).await?;
                    if self.tick_num % 100 == 0 {
                        crate::ledger::emit(json!({"event":"mine_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "target":[target.0,target.1,target.2],"result":format!("{result:?}"),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                "has_path":self.stepper.has_path(),"path_target":self.path_target.map(|p| [p.0,p.1,p.2]),
                                "chase":self.chase.map(|c| (self.tick_num.saturating_sub(c.2), [c.0.0,c.0.1,c.0.2]))}));
                    }
                    match result {
                        DigResult::Breaking => self.last_dig_tick = self.tick_num,
                        DigResult::Wet => {}
                        DigResult::Done => {
                            if let Some(s) = &mut self.active_suite {
                                if !s.mined_positions.contains(&target) {
                                    s.mined_positions.push(target);
                                }
                            }
                        }
                        DigResult::Unbreakable => {
                            self.log_skip(target, "unbreakable");
                            self.active_suite.as_mut().unwrap().skipped.insert(target);
                        }
                        DigResult::OutOfReach => {
                            if self.chase_out_of_reach(tx_wire, target).await? {
                                self.log_skip(target, "out of reach");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                        }
                    }
                } else if self.tick_num >= self.settle_until_tick && !self.retry_skipped_once() {
                    advance = true;
                }
            }
            SuiteStep::Pickup => {
                if self.tick_num % 100 == 0 {
                    let items: Vec<_> = self
                        .entities
                        .by_id
                        .values()
                        .filter(|e| e.is_item)
                        .map(|e| [e.xyz[0], e.xyz[1], e.xyz[2]])
                        .take(8)
                        .collect();
                    let n_items = self.entities.by_id.values().filter(|e| e.is_item).count();
                    crate::ledger::emit(json!({"event":"pickup_work","worker":self.name,
                            "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"items":n_items,"near":items,
                            "mined_left":self.active_suite.as_ref().map(|s| s.mined_positions.len()),
                            "has_path":self.stepper.has_path()}));
                }
                let last_pickup = {
                    let n = self.entities.by_id.values().filter(|e| e.is_item).count();
                    let now = self.tick_num;
                    let s = self.active_suite.as_mut().unwrap();
                    if s.pickup_items_left.is_none_or(|(left, _)| n != left) {
                        s.pickup_items_left = Some((n, now));
                    }
                    s.pickup_items_left.map_or(now, |(_, t)| t)
                };
                let nearest = {
                    let ignored = &self.active_suite.as_ref().unwrap().ignored_items;
                    // the drop it is on its way to stays the target, unless another lies right beside the way:
                    // two about as far off took turns with every step, and the bot stood between them until
                    // both despawned (mine_ores)
                    let going_to = self.active_suite.as_ref().unwrap().pickup_item;
                    let p = self.pose.xyz;
                    // 10 s without a pickup: only the drop it is on its way to, whatever lies beside the way. Two of
                    // those took turns too, each turn restarted the stall count, and the bot paced on one spot until
                    // the drops despawned (mine_ores/3d890639bf)
                    let beside = if self.tick_num > last_pickup + 200 {
                        0.0
                    } else {
                        2.5 * 2.5
                    };
                    self.entities
                        .by_id
                        .values()
                        .filter(|e| e.is_item && !ignored.contains(&e.id))
                        .map(|e| {
                            (
                                (e.xyz[0] - p[0]).powi(2)
                                    + (e.xyz[1] - p[1]).powi(2)
                                    + (e.xyz[2] - p[2]).powi(2),
                                e,
                            )
                        })
                        .filter(|(d2, _)| *d2 <= 28.0 * 28.0)
                        .min_by(|a, b| {
                            let rank = |(d2, e): &(f64, &crate::entities::TrackedEntity)| {
                                (*d2 > beside && going_to != Some(e.id), *d2)
                            };
                            rank(a)
                                .partial_cmp(&rank(b))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .map(|(d2, e)| (d2.sqrt(), e.id, e.xyz))
                };
                if let Some((dist, item_id, item_xyz)) = nearest {
                    let s = self.active_suite.as_mut().unwrap();
                    s.pickup_wait_until = 0;
                    s.pickup_item = Some(item_id);
                    let goal = nearest_standable(
                        &self.world,
                        (
                            item_xyz[0].floor() as i32,
                            item_xyz[1].floor() as i32,
                            item_xyz[2].floor() as i32,
                        ),
                    );
                    // per cell, not per item: two drops in one pocket took turns being the nearest and each
                    // turn restarted the count, so neither the carve nor the give-up came (mine_ores timeouts)
                    let icell = (
                        item_xyz[0].floor() as i32,
                        item_xyz[1].floor() as i32,
                        item_xyz[2].floor() as i32,
                    );
                    let stalled = self.stall_ticks((icell.0, icell.1 - 4096, icell.2), dist);
                    let horiz = ((item_xyz[0] - self.pose.xyz[0]).powi(2)
                        + (item_xyz[2] - self.pose.xyz[2]).powi(2))
                    .sqrt();
                    let above = item_xyz[1] - self.pose.xyz[1];
                    if horiz < 1.6 && above > 1.8 && above < 3.3 && self.stepper.on_ground {
                        // in a hole in the wall above: pickup reaches 0.5 over the head, a jump reaches it
                        self.stepper.trigger_jump();
                    }
                    if stalled > 600 {
                        // no closer in 30 s: leave it, and the others in its cell
                        let in_cell: Vec<i32> = self
                            .entities
                            .by_id
                            .values()
                            .filter(|e| {
                                e.is_item
                                    && (
                                        e.xyz[0].floor() as i32,
                                        e.xyz[1].floor() as i32,
                                        e.xyz[2].floor() as i32,
                                    ) == icell
                            })
                            .map(|e| e.id)
                            .collect();
                        let ignored = &mut self.active_suite.as_mut().unwrap().ignored_items;
                        ignored.insert(item_id);
                        ignored.extend(in_cell);
                        self.stepper.clear_path();
                        self.chase = None;
                    } else if stalled > 60 {
                        // an item on a ledge, a block top or in a hole: climb, carve or dig to it like goto
                        if !(self.stepper.has_path() && self.path_target.is_none()) {
                            self.stepper.clear_path();
                            self.path_target = None;
                            // toward the item's own cell, not the standable cell beside it: an ore's drop
                            // in its pocket in the tunnel wall is out of pickup range from the tunnel, and
                            // carving the block over the pocket lets the bot step in
                            let cell = [
                                item_xyz[0].floor() as i32,
                                item_xyz[1].floor() as i32,
                                item_xyz[2].floor() as i32,
                            ];
                            // a pillar only for a drop 2+ above the feet: one a block up beside the tunnel is
                            // carved to, the pillar made the bot jump in place under it
                            let high = cell[1] >= self.grounded_block_pos().1 + 2;
                            self.unstick_toward(tx_wire, cell, high, true).await?;
                        }
                    } else {
                        let _ = self.walk_toward_exact(goal);
                    }
                } else {
                    // no drop is tracked within 28: a mined spot within 20 has none left (its drop would be
                    // tracked). Going to each in turn (80 ticks for one the bot cannot reach) took 49 spots
                    // over 3 minutes after every drop was picked up (mine_ores timeouts)
                    {
                        let p = self.pose.xyz;
                        let s = self.active_suite.as_mut().unwrap();
                        s.mined_positions.retain(|m| {
                            (f64::from(m.0) + 0.5 - p[0]).powi(2)
                                + (f64::from(m.1) - p[1]).powi(2)
                                + (f64::from(m.2) + 0.5 - p[2]).powi(2)
                                > 20.0 * 20.0
                        });
                    }
                    let next_idx = {
                        let s = self.active_suite.as_ref().unwrap();
                        let px = self.pose.xyz[0];
                        let py = self.pose.xyz[1];
                        let pz = self.pose.xyz[2];
                        s.mined_positions
                            .iter()
                            .enumerate()
                            .min_by(|(_, a), (_, b)| {
                                let da = (f64::from(a.0) + 0.5 - px).powi(2)
                                    + (f64::from(a.1) - py).powi(2)
                                    + (f64::from(a.2) + 0.5 - pz).powi(2);
                                let db = (f64::from(b.0) + 0.5 - px).powi(2)
                                    + (f64::from(b.1) - py).powi(2)
                                    + (f64::from(b.2) + 0.5 - pz).powi(2);
                                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .map(|(idx, &pos)| (idx, pos))
                    };
                    if let Some((idx, mpos)) = next_idx {
                        let dx = self.pose.xyz[0] - (f64::from(mpos.0) + 0.5);
                        let dz = self.pose.xyz[2] - (f64::from(mpos.2) + 0.5);
                        let dy = (self.pose.xyz[1] - f64::from(mpos.1)).abs();
                        if dx * dx + dz * dz <= 0.9 * 0.9 && dy <= 2.2 {
                            let s = self.active_suite.as_mut().unwrap();
                            if s.pickup_wait_until == 0 {
                                s.pickup_wait_until = self.tick_num + 4;
                            } else if self.tick_num >= s.pickup_wait_until {
                                s.mined_positions.remove(idx);
                                s.pickup_wait_until = 0;
                                s.pickup_target_started = 0;
                            }
                        } else {
                            let timed_out = {
                                let s = self.active_suite.as_mut().unwrap();
                                s.pickup_wait_until = 0;
                                if s.pickup_target_started == 0 {
                                    s.pickup_target_started = self.tick_num;
                                }
                                self.tick_num.saturating_sub(s.pickup_target_started) >= 80
                            };
                            if timed_out {
                                let s = self.active_suite.as_mut().unwrap();
                                s.mined_positions.remove(idx);
                                s.pickup_target_started = 0;
                            } else {
                                let goal = nearest_standable(&self.world, mpos);
                                let _ = self.walk_toward_exact(goal);
                            }
                        }
                    } else {
                        let s = self.active_suite.as_mut().unwrap();
                        if s.pickup_wait_until == 0 {
                            s.pickup_wait_until = self.tick_num + 8;
                        } else if self.tick_num >= s.pickup_wait_until {
                            advance = true;
                        }
                    }
                }
            }
        }

        if let Some(reason) = fail_reason {
            self.finish_suite(tx_wire, false, &reason).await?;
            return Ok(());
        }
        if advance {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            self.set_sneak(tx_wire, false).await?;
            if let Some(s) = &mut self.active_suite {
                s.steps.pop_front();
                s.goto_best = f64::MAX;
                s.goto_best_tick = 0;
                s.detour = false;
                s.detours = 0;
                s.detour_after = 0;
                s.dump_start_count = None;
                s.wait_until_tick = 0;
                s.step_started_tick = self.tick_num;
                s.pillar_wait_until = 0;
                s.last_pillar_y = None;
                s.pickup_wait_until = 0;
                s.pickup_target_started = 0;
                s.tried_water = false;
                s.water_wait_until = 0;
                s.defend_clear_ticks = 0;
                s.chest_idx = 0;
                s.chest_open_sent_tick = 0;
                s.chest_click_cooldown_until = 0;
                s.last_dump_slot = None;
                s.no_blocks_since = None;
                s.arrived = None;
                s.inside_since = None;
                s.pickup_items_left = None;
                s.take_start_count = None;
                s.scaffolds_placed.clear();
                s.skip_retried = false;
                if s.steps.is_empty() {
                    self.finish_suite(tx_wire, true, "-").await?;
                }
            }
        }
        Ok(())
    }

    async fn finish_suite(
        &mut self,
        tx_wire: &mut WireWriter,
        ok: bool,
        reason: &str,
    ) -> Result<()> {
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
        self.stepper.swim_up = false;
        self.set_sneak(tx_wire, false).await?;
        if let Some(s) = self.active_suite.take() {
            self.suite_rest_until = self.tick_num + 100;
            let moved = self.dist_accum.round() as u64;
            let _ = (
                s.start_pos,
                s.step_started_tick,
                s.blocks_moved,
                s.last_pillar_y,
            );
            self.send_suite(
                tx_wire,
                &json!({
                    "type": "suite_done",
                    "caseId": s.case_id,
                    "ok": ok,
                    "reason": reason,
                    "blocksMoved": moved,
                    "deaths": s.deaths,
                }),
            )
            .await?;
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

    /// Walks within 3.7 blocks of `target`. Returns `true` if A* found a full path to reach range.
    fn walk_toward(&mut self, target: (i32, i32, i32)) -> bool {
        let _t = crate::prof::WALK.time();
        if self.stepper.has_path() && self.path_target == Some(target) {
            return true;
        }
        if self.under_hole(target) {
            return false;
        }
        if self.path_target == Some(target) && self.tick_num < self.repath_cooldown_until {
            return false;
        }
        self.path_target = Some(target);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        // a repeat search for a target the last one fell short of gets a big budget: in the trench the way
        // to a rim block leads out of the cut and round, past the small budget, and the bot stood at the
        // end of a partial path until the skip (64-bot runs stalled with thousands of blocks left)
        // only for a near target (a dig target): on a long trip a partial path is the normal step, and the
        // wide search with its 40-tick wait slowed travel (terrain_nav 119 -> 112 of 125)
        let near =
            (start.0 - target.0).abs() + (start.1 - target.1).abs() + (start.2 - target.2).abs()
                <= 32;
        // lease clear: the reach walk finds the cells in reach; a wide search toward one block in the pit
        // mostly fails, and walk_toward was 12 s of a 4-bot Engine's minute (two 60k-node searches a miss)
        let lease_clear = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_AREA");
        let wide = near && self.walk_short == Some(target) && !lease_clear;
        let budget = if wide {
            WIDE_NODES
        } else {
            path_budget(start, target, TRAVEL_NODES)
        };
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
            budget,
        );
        if let Some(p) = path {
            let full = p.last().is_some_and(|&(x, y, z)| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            });
            if !p.is_empty() {
                self.stepper.set_path(p);
                self.walk_short = (!full).then_some(target);
                return full;
            }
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
            budget,
        ) {
            let full = p.last().is_some_and(|&(x, y, z)| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            });
            if !p.is_empty() {
                self.stepper.set_path(p);
            }
            if !full {
                self.repath_cooldown_until =
                    self.tick_num + if wide || lease_clear { 40 } else { 6 };
            }
            self.walk_short = (!full).then_some(target);
            return full;
        }
        self.repath_cooldown_until = self.tick_num + if wide || lease_clear { 40 } else { 6 };
        self.walk_short = Some(target);
        false
    }

    fn pillar_target_cell(&self, x: i32, z: i32) -> (i32, i32, i32) {
        pillar_target_cell(&self.world, self.pose.block_pos().1, x, z)
    }

    /// No path leads to `target`: get closer another way. Pours water to drop down a cliff (once per suite
    /// run), mines the block underfoot to go down, pillars up, bridges over a gap, or mines through the block
    /// ahead.
    /// The neighbour cell whose floor block holds the bot up when its own cell has air under it: the
    /// bounding box (0.3 each way) overlaps that block.
    fn supporting_cell(&self, here: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let [px, _, pz] = self.pose.xyz;
        let mut best: Option<(f64, (i32, i32, i32))> = None;
        for dx in -1..=1 {
            for dz in -1..=1 {
                let (x, z) = (here.0 + dx, here.2 + dz);
                if (dx, dz) == (0, 0) || !self.world.is_solid(x, here.1 - 1, z) {
                    continue;
                }
                let overlaps = px + 0.3 > f64::from(x)
                    && px - 0.3 < f64::from(x + 1)
                    && pz + 0.3 > f64::from(z)
                    && pz - 0.3 < f64::from(z + 1);
                if !overlaps
                    || self.world.is_solid(x, here.1, z)
                    || self.world.is_solid(x, here.1 + 1, z)
                {
                    continue;
                }
                let d = (f64::from(x) + 0.5 - px).hypot(f64::from(z) + 0.5 - pz);
                if best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, (x, here.1, z)));
                }
            }
        }
        best.map(|(_, c)| c)
    }

    /// A standable dry cell within 2 sideways of the target, at most 4 below the feet and no higher than
    /// one above them, closest to the target sideways and then to the bot.
    fn foot_of(&self, target: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let here = self.pose.block_pos();
        let mut best: Option<((i32, i32), (i32, i32, i32))> = None;
        for dx in -2..=2i32 {
            for dz in -2..=2i32 {
                let (x, z) = (target.0 + dx, target.2 + dz);
                for y in (here.1 - 4..=here.1 + 1).rev() {
                    if y >= target.1 {
                        continue;
                    }
                    if movement::is_standable_dry(&self.world, x, y, z) {
                        let side = dx.abs().max(dz.abs());
                        let far = (x - here.0).abs() + (z - here.2).abs() + (y - here.1).abs();
                        if best.is_none_or(|(k, _)| (side, far) < k) {
                            best = Some(((side, far), (x, y, z)));
                        }
                        break;
                    }
                }
            }
        }
        best.map(|(_, c)| c)
    }

    /// Where the bot lands stepping off toward the target: the first cell ahead (straight or diagonal)
    /// with a floor at most 4 below the feet and room for the body, no fluid.
    fn drop_landing(&self, here: (i32, i32, i32), target: [i32; 3]) -> Option<(i32, i32, i32)> {
        let (sx, sz) = ((target[0] - here.0).signum(), (target[2] - here.2).signum());
        for (ax, az) in [
            (here.0 + sx, here.2 + sz),
            (here.0 + sx, here.2),
            (here.0, here.2 + sz),
        ] {
            if (ax, az) == (here.0, here.2) {
                continue;
            }
            if self.world.is_solid(ax, here.1, az) || self.world.is_solid(ax, here.1 + 1, az) {
                continue;
            }
            for y in (here.1 - 4..here.1).rev() {
                if self.world.is_solid(ax, y - 1, az) {
                    if !self.world.touches_fluid(ax, y, az) && !self.world.is_solid(ax, y + 1, az) {
                        return Some((ax, y, az));
                    }
                    break;
                }
            }
        }
        None
    }

    /// Out of blocks to seal with: walk to the nearest dropped item within 20 (the area's mined blocks lie
    /// where they fell). False when there is none, or after 15 s without getting closer to it.
    fn fetch_drop_for_blocks(&mut self) -> bool {
        let p = self.pose.xyz;
        let ignored = self
            .active_suite
            .as_ref()
            .map(|s| s.ignored_items.clone())
            .unwrap_or_default();
        let Some((d, id, xyz)) = self
            .entities
            .by_id
            .values()
            .filter(|e| e.is_item && !ignored.contains(&e.id))
            .map(|e| {
                (
                    ((e.xyz[0] - p[0]).powi(2)
                        + (e.xyz[1] - p[1]).powi(2)
                        + (e.xyz[2] - p[2]).powi(2))
                    .sqrt(),
                    e.id,
                    e.xyz,
                )
            })
            .filter(|(d, _, _)| *d <= 20.0)
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        else {
            return false;
        };
        if self.stall_ticks((id, 0, i32::MIN), d) > 300 {
            if let Some(s) = &mut self.active_suite {
                s.ignored_items.insert(id);
            }
            self.chase = None;
            return false;
        }
        let goal = nearest_standable(
            &self.world,
            (
                xyz[0].floor() as i32,
                xyz[1].floor() as i32,
                xyz[2].floor() as i32,
            ),
        );
        let _ = self.walk_toward_exact(goal);
        true
    }

    /// Fluid in the area, or blocks of it still beside some, when every plug has been set: what runs off takes its time,
    /// and a plug may have missed. Every plug may be tried again then, 8 times. (A bot that digs a box in seconds was
    /// done before the water had drained and left the blocks it had touched: clear_seal.)
    fn seal_again(&mut self, boxes: &[Box3], excluded: &[Box3]) -> bool {
        let world = &self.world;
        let left = boxes.iter().any(|b| {
            (b.y..=b.top).any(|y| {
                (b.z..=b.south).any(|z| {
                    (b.x..=b.east).any(|x| {
                        !in_any_box(excluded, x, y, z)
                            && (world.is_fluid(x, y, z)
                                || world.is_solid(x, y, z)
                                    && world.touches_fluid_side_or_top(x, y, z))
                    })
                })
            })
        });
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if !left || s.seal_rounds >= 8 {
            return false;
        }
        s.seal_rounds += 1;
        s.plugged_fluids.clear();
        s.clear_empty_since = None;
        true
    }

    /// Nothing but skipped blocks left: forget the skips once and try them again from where the bot is
    /// now (a block skipped from the rim above it is often in reach from the pit). True if it did.
    fn retry_skipped_once(&mut self) -> bool {
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if s.skip_retried || s.skipped.is_empty() {
            return false;
        }
        s.skip_retried = true;
        s.skipped.clear();
        self.chase = None;
        true
    }

    /// A path the fallbacks set (path_target None: a step up, into a carved cell) gets 80 ticks; one the
    /// bot cannot take (a step two blocks up) is dropped so the fallbacks run again.
    fn expire_fallback_path(&mut self) {
        if self.stepper.has_path() && self.path_target.is_none() {
            let since = *self.fallback_path_since.get_or_insert(self.tick_num);
            if self.tick_num.saturating_sub(since) > 80 {
                self.stepper.clear_path();
                self.fallback_path_since = None;
            }
        } else {
            self.fallback_path_since = None;
        }
    }

    /// The feet's block, but while in a jump the block it jumped from: a pillar's next block and a step
    /// "one up" are measured from there.
    fn grounded_block_pos(&self) -> (i32, i32, i32) {
        let p = self.pose.block_pos();
        if !self.stepper.on_ground
            && !self.stepper.in_water
            && self.ground_y != i32::MIN
            && p.1 > self.ground_y
            && self.pose.xyz[1] - f64::from(self.ground_y) < 1.4
        {
            (p.0, self.ground_y, p.2)
        } else {
            p
        }
    }

    async fn unstick_toward(
        &mut self,
        tx_wire: &mut WireWriter,
        target: [i32; 3],
        allow_pillar: bool,
        allow_bridge: bool,
    ) -> Result<()> {
        // it stands only because the server has not answered yet: nothing is in the way
        if self.held_ticks > 0 {
            return Ok(());
        }
        let mut here = self.grounded_block_pos();
        let afloat = !self.stepper.on_ground
            && (self.stepper.in_water
                || self
                    .world
                    .is_water(here.0, (self.pose.xyz[1] - 0.3).floor() as i32, here.2));
        if afloat {
            // (bobbing at the surface it is in one cell and the one over it by turns: it began on another block each time)
            here.1 = (self.pose.xyz[1] + 0.25).floor() as i32;
        }
        if self.step_climb_out(tx_wire, here, target).await? {
            return Ok(());
        }
        let mut branch: String = String::new();
        // afloat with the way out to be dug: under water and off the ground that takes up to 25 times as long. The water that
        // runs in blocked off first, or a block to stand on
        if afloat && self.active_lease.is_some() && self.inv.has_placeable_block(None) {
            let lid = (here.0, here.1 + 2, here.2);
            let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
            let water = |c: &(i32, i32, i32)| {
                self.world.is_water(c.0, c.1, c.2)
                    && self.world.find_place_support(c.0, c.1, c.2).is_some()
            };
            let cell = if self.world.is_solid(lid.0, lid.1, lid.2) {
                [1, 0]
                    .into_iter()
                    .flat_map(|dy| sides.map(|(dx, dz)| (here.0 + dx, here.1 + dy, here.2 + dz)))
                    .find(water)
                    .filter(|_| self.boxed_in(lid))
            } else {
                let walled = sides
                    .iter()
                    .any(|(dx, dz)| self.world.is_solid(here.0 + dx, here.1 + 1, here.2 + dz));
                let head_out = !self.world.is_water(here.0, here.1 + 1, here.2);
                Some((here.0, here.1 - 1, here.2)).filter(|c| walled && head_out && water(c))
            };
            if let Some(c) = cell {
                let r = self.try_place_block(tx_wire, c, None).await?;
                if matches!(r, PlaceOutcome::Placed) {
                    crate::ledger::emit(
                        json!({"event":"water_block","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz}),
                    );
                    return Ok(());
                }
            }
        }
        // in rock with nothing to dig it but its hands: straight up on a pillar, one block to dig for each it rises
        // (a step takes three, 25 s of them: 80 s for the first five)
        let allow_pillar = allow_pillar || {
            let slow = |x: i32, y: i32, z: i32| {
                self.world.is_solid(x, y, z)
                    && self
                        .world
                        .get_block(x, y, z)
                        .is_some_and(|st| self.inv.best_tool_for(st, true, false).1 > 60)
            };
            let (dx, dz) = (target[0] - here.0, target[2] - here.2);
            let (sx, sz) = if dx.abs() >= dz.abs() {
                (dx.signum(), 0)
            } else {
                (0, dz.signum())
            };
            let lid = (here.0, here.1 + 2, here.2);
            !self.stepper.in_water
                && slow(here.0 + sx, here.1, here.2 + sz)
                && slow(here.0 + sx, here.1 + 1, here.2 + sz)
                && !(self.world.is_solid(lid.0, lid.1, lid.2)
                    && (self.world.is_unbreakable(lid.0, lid.1, lid.2)
                        || self.world.touches_fluid(lid.0, lid.1, lid.2)))
        };
        // a gap to bridge: the floor ahead toward the target is missing
        let gap_ahead = {
            let (sx, sz) = ((target[0] - here.0).signum(), (target[2] - here.2).signum());
            (sx != 0 || sz != 0)
                && [
                    (here.0 + sx, here.2 + sz),
                    (here.0 + sx, here.2),
                    (here.0, here.2 + sz),
                ]
                .iter()
                .filter(|&&(x, z)| (x, z) != (here.0, here.2))
                .all(|&(x, z)| !self.world.is_solid(x, here.1 - 1, z))
        };
        // a wall it may not dig (locked land, a build): over it, on a pillar beside it
        if self.active_lease.is_some() || !self.world.kept_boxes.is_empty() {
            let (dx, dz) = (target[0] - here.0, target[2] - here.2);
            let (sx, sz) = if dx.abs() >= dz.abs() {
                (dx.signum(), 0)
            } else {
                (0, dz.signum())
            };
            let ahead = (here.0 + sx, here.1, here.2 + sz);
            let kept = |dy: i32| {
                self.world.is_solid(ahead.0, ahead.1 + dy, ahead.2)
                    && self.world.is_kept(ahead.0, ahead.1 + dy, ahead.2)
            };
            let open = |dy: i32| !self.world.is_solid(ahead.0, ahead.1 + dy, ahead.2);
            if (sx, sz) != (0, 0)
                && kept(-1)
                && open(0)
                && open(1)
                && self.pillar_cells.contains(&(here.0, here.1 - 1, here.2))
            {
                self.stepper.set_path(vec![ahead]);
                self.path_target = None;
                return Ok(());
            }
            if (sx, sz) != (0, 0)
                && (kept(0) || kept(1))
                && !self.world.is_solid(here.0, here.1 + 2, here.2)
                && self.inv.has_placeable_block(None)
            {
                let cell = self.pillar_target_cell(here.0, here.2);
                if matches!(
                    self.try_place_block(tx_wire, cell, None).await?,
                    PlaceOutcome::Placed
                ) {
                    self.pillar_cells.insert(cell);
                }
                return Ok(());
            }
        }
        // water beside the block over its head: that blocked off first, and with no way to it steps up the side, not a pillar
        // (it stood under one for 80 s and did nothing)
        let lid = (here.0, here.1 + 2, here.2);
        // (not under one it may not dig, the base's floor: with steps up the side the bots dug themselves into the wall of the
        // hole and stood there for minutes, step_climb_out leads out through the opening)
        let lid_wet = self.active_lease.is_some()
            && self.world.is_solid(lid.0, lid.1, lid.2)
            && !self.world.is_unbreakable(lid.0, lid.1, lid.2)
            && self.world.touches_fluid(lid.0, lid.1, lid.2);
        if lid_wet && allow_pillar && target[1] > here.1 + 1 {
            if let Some(c) = self.dry_off(tx_wire, lid).await? {
                crate::ledger::emit(
                    json!({"event":"lid_dry","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz}),
                );
                return Ok(());
            }
        }
        let tried_water = self.active_suite.as_ref().is_some_and(|s| s.tried_water);
        let bucket = self.inv.find_item_named("water_bucket");
        if self.active_suite.is_some()
            && target[1] < here.1 - 3
            && !tried_water
            && bucket.is_some()
            && !dig_down_safe(&self.world, here)
        {
            if let Some(choice) = bucket {
                self.select_slot_choice(tx_wire, choice).await?;
                // Aim down slightly outward toward the edge if possible so the water falls down the side.
                let step_x = (target[0] - here.0).signum();
                let step_z = (target[2] - here.2).signum();
                let (yaw, pitch) = if step_x != 0 || step_z != 0 {
                    look_at(
                        self.pose.xyz[0],
                        self.pose.xyz[1] + 1.62,
                        self.pose.xyz[2],
                        self.pose.xyz[0] + f64::from(step_x) * 0.45,
                        self.pose.xyz[1],
                        self.pose.xyz[2] + f64::from(step_z) * 0.45,
                    )
                } else {
                    (self.pose.angles[0], 89.0)
                };
                // no movement packet here: the server kicks a client that sends two positions in one
                // tick, and the use-item packet carries the aim; the tick's own packet sends the pose
                self.pose.angles = [yaw, pitch];
                self.block_seq += 1;
                tx_wire
                    .send(SB_USE_ITEM, &encode_use_item(0, self.block_seq, yaw, pitch))
                    .await?;
                let flow_ticks = u64::from((here.1 - target[1]).max(1) as u32) * 5 + 8;
                if let Some(s) = &mut self.active_suite {
                    s.tried_water = true;
                    s.water_wait_until = self.tick_num + flow_ticks.min(60);
                }
                self.path_target = None;
            }
            branch = "water".into();
        } else if let Some(sup) = (self.stepper.on_ground
            && !self.world.is_solid(here.0, here.1 - 1, here.2)
            && !self.stepper.has_path())
        .then(|| self.supporting_cell(here))
        .flatten()
        {
            // standing on the rim of the block that holds us (air under our own cell, a 1-wide column
            // left of a tower): every step is off a ledge and digging down mines nothing; get onto it
            self.stepper.set_path(vec![sup]);
            self.path_target = None;
            branch = format!("center {sup:?}");
        } else if target[1] < here.1
            && dig_down_safe(&self.world, here)
            // (a block that holds water back stays: on from its top)
            && !(self.active_lease.is_some() && self.world.touches_fluid_side_or_top(here.0, here.1 - 1, here.2))
        {
            // No walkable way down (a pillar, a pit's rim): mine the block under the feet and
            // ride it down, like the client's descend move.
            self.stepper.clear_path();
            let r = self
                .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                .await?;
            branch = format!("dig_down {r:?}");
        } else if allow_pillar
            && !lid_wet
            && target[1] > here.1 + 1
            && self.inv.has_placeable_block(None)
            // a pillar starts from the cell at the feet: one far below (swimming over deep water, standing on
            // stairs or trapdoors) is out of reach and the place failed forever ('pillar TooFar')
            && self.pillar_target_cell(here.0, here.2).1 >= here.1 - 1
        {
            let over_head = (here.0, here.1 + 2, here.2);
            if self.world.is_solid(over_head.0, over_head.1, over_head.2) {
                // an overhang over the pillar: mine through it (or carve steps when it cannot be mined)
                if !self
                    .world
                    .is_unbreakable(over_head.0, over_head.1, over_head.2)
                    && !self
                        .world
                        .touches_fluid(over_head.0, over_head.1, over_head.2)
                {
                    let r = self.drive_break(tx_wire, over_head).await?;
                    branch = format!("pillar_overhead {r:?}");
                }
            } else {
                let cell = self.pillar_target_cell(here.0, here.2);
                let plant = self
                    .world
                    .get_block(cell.0, cell.1, cell.2)
                    .is_some_and(|st| {
                        let b = registry::block_info(st);
                        !b.is_air() && !b.is_fluid() && !b.is_solid() && !b.is_unbreakable()
                    });
                let aside = (plant && self.world.is_kept(cell.0, cell.1, cell.2))
                    .then(|| {
                        [(1, 0), (-1, 0), (0, 1), (0, -1)]
                            .map(|(dx, dz)| (here.0 + dx, here.1, here.2 + dz))
                            .into_iter()
                            .find(|&(x, y, z)| {
                                let w = &self.world;
                                w.is_solid(x, y - 1, z)
                                    && w.get_block(x, y, z)
                                        .is_some_and(|st| registry::block_info(st).is_air())
                                    && !w.is_solid(x, y + 1, z)
                            })
                    })
                    .flatten();
                if let Some(c) = aside {
                    // a torch the tunnel keeps: the pillar goes up beside it
                    self.stepper.set_path(vec![c]);
                    self.path_target = None;
                    branch = format!("pillar_beside {c:?}");
                } else if plant {
                    // a flower in the pillar's cell: no block goes over it, and the pillar failed in a
                    // loop under the job's last block (64-bot trench, an oxeye daisy)
                    let r = self.drive_break(tx_wire, cell).await?;
                    branch = format!("pillar_plant {r:?}");
                } else {
                    let r = self.try_place_block(tx_wire, cell, None).await?;
                    if matches!(r, PlaceOutcome::Placed) && self.active_lease.is_some() {
                        if self.pillar_cells.len() > 256 {
                            let world = &self.world;
                            self.pillar_cells.retain(|c| world.is_solid(c.0, c.1, c.2));
                        }
                        self.pillar_cells.insert(cell);
                    }
                    branch = format!("pillar {r:?}");
                }
            }
        } else if let Some(land) = (target[1] < here.1 - 1 && gap_ahead && !self.stepper.has_path())
            .then(|| self.drop_landing(here, target))
            .flatten()
        {
            // a target down in a pit, standing on its rim: step off (at most 4 down) instead of
            // bridging over the pit toward it
            self.stepper.set_path(vec![land]);
            self.path_target = None;
            branch = format!("drop {land:?}");
        } else if allow_bridge
            && gap_ahead
            && target[1] >= here.1 - 1
            && self.inv.has_placeable_block(None)
            // swimming in open water: swim on (out there no block has anything to hold on to)
            && !(self.stepper.in_water
                && self.world.is_fluid(here.0 + (target[0] - here.0).signum(), here.1 - 1, here.2 + (target[2] - here.2).signum()))
        {
            let step_x = (target[0] - here.0).signum();
            let step_z = (target[2] - here.2).signum();
            let candidates = if step_x != 0 && step_z != 0 {
                vec![
                    (here.0 + step_x, here.1 - 1, here.2),
                    (here.0, here.1 - 1, here.2 + step_z),
                ]
            } else {
                vec![(here.0 + step_x, here.1 - 1, here.2 + step_z)]
            };
            let mut placed = false;
            for c in candidates {
                if !self.world.is_solid(c.0, c.1, c.2) {
                    self.set_sneak(tx_wire, true).await?;
                    self.sneak_tick = self.tick_num;
                    let r = self.try_place_block(tx_wire, c, None).await?;
                    branch = format!("bridge {c:?} {r:?}");
                    if matches!(r, PlaceOutcome::Placed) {
                        placed = true;
                        self.bridge_step = Some((c, self.tick_num + 60));
                        break;
                    }
                }
            }
            if !placed {
                let head = (here.0 + step_x, here.1 + 1, here.2 + step_z);
                let feet = (here.0 + step_x, here.1, here.2 + step_z);
                let to_break = if self.world.is_solid(head.0, head.1, head.2)
                    && !self.world.touches_fluid(head.0, head.1, head.2)
                {
                    Some(head)
                } else if self.world.is_solid(feet.0, feet.1, feet.2)
                    && !self.world.touches_fluid(feet.0, feet.1, feet.2)
                {
                    Some(feet)
                } else {
                    None
                };
                if let Some(bpos) = to_break {
                    let r = self.drive_break(tx_wire, bpos).await?;
                    branch = format!("bridge_carve {bpos:?} {r:?}");
                } else if branch.is_empty() {
                    branch = "bridge_nothing".into();
                }
            }
        } else {
            let (mut ahead_x, mut ahead_z) =
                ((target[0] - here.0).signum(), (target[2] - here.2).signum());
            if ahead_x == 0 && ahead_z == 0 && target[1] > here.1 {
                // right under the target: carve the steps up into whichever side is solid
                if let Some((dx, dz)) = [(1, 0), (0, 1), (-1, 0), (0, -1)]
                    .into_iter()
                    .find(|&(dx, dz)| self.world.is_solid(here.0 + dx, here.1, here.2 + dz))
                {
                    (ahead_x, ahead_z) = (dx, dz);
                }
            }
            if ahead_x != 0 && ahead_z != 0 {
                // a diagonal step needs both corners open for the body; with one blocked the bot stood
                // stepping into the free diagonal cell for good (mine_ores pickups): go along one axis,
                // the longer one, and carve that way
                let blocked = |x: i32, z: i32| {
                    self.world.is_solid(x, here.1, z) || self.world.is_solid(x, here.1 + 1, z)
                };
                if blocked(here.0 + ahead_x, here.2) || blocked(here.0, here.2 + ahead_z) {
                    if (target[0] - here.0).abs() >= (target[2] - here.2).abs() {
                        ahead_z = 0;
                    } else {
                        ahead_x = 0;
                    }
                }
            }
            // a step up that needs a block it may not dig (lava or water beside it, bedrock) never comes: it tried the same
            // one every 5 s for good. Another side, the ones toward the target first
            if target[1] > here.1 && (ahead_x, ahead_z) != (0, 0) {
                let closed = |dx: i32, dz: i32| {
                    let (x, y, z) = (here.0 + dx, here.1, here.2 + dz);
                    let stuck = |c: (i32, i32, i32)| {
                        self.world.is_solid(c.0, c.1, c.2)
                            && (self.world.is_unbreakable(c.0, c.1, c.2)
                                || self.world.is_kept(c.0, c.1, c.2)
                                || self.world.touches_fluid(c.0, c.1, c.2))
                    };
                    self.world.is_solid(x, y, z)
                        && [(here.0, y + 2, here.2), (x, y + 1, z), (x, y + 2, z)]
                            .into_iter()
                            .any(stuck)
                };
                if closed(ahead_x, ahead_z) {
                    let mut sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
                    sides.sort_by_key(|&(dx, dz)| {
                        (target[0] - here.0 - dx).abs() + (target[2] - here.2 - dz).abs()
                    });
                    if let Some(&(dx, dz)) = sides.iter().find(|&&(dx, dz)| {
                        self.world.is_solid(here.0 + dx, here.1, here.2 + dz) && !closed(dx, dz)
                    }) {
                        (ahead_x, ahead_z) = (dx, dz);
                    }
                }
            }
            let head = (here.0 + ahead_x, here.1 + 1, here.2 + ahead_z);
            let feet = (here.0 + ahead_x, here.1, here.2 + ahead_z);
            let breakable = |w: &World, c: (i32, i32, i32)| {
                w.is_solid(c.0, c.1, c.2)
                    && !w.is_unbreakable(c.0, c.1, c.2)
                    && !w.touches_fluid(c.0, c.1, c.2)
            };
            let to_break = if target[1] > here.1 && self.world.is_solid(feet.0, feet.1, feet.2) {
                // Up a wall with nothing to pillar with: carve a step. Standing on the block ahead needs it
                // and the one over it clear, and room over our own head for the jump.
                [
                    (here.0, here.1 + 2, here.2),
                    (head.0, head.1 + 1, head.2),
                    head,
                ]
                .into_iter()
                .find(|&c| {
                    // (shut in, a wet block as well: afloat under one, a bot stepped at the ledge beside it for good)
                    breakable(&self.world, c)
                        || self.world.is_solid(c.0, c.1, c.2)
                            && !self.world.is_unbreakable(c.0, c.1, c.2)
                            && self.boxed_in(c)
                })
            } else if self.world.is_solid(feet.0, feet.1, feet.2)
                && self.active_lease.is_some()
                && !breakable(&self.world, feet)
                && [
                    head,
                    (head.0, head.1 + 1, head.2),
                    (here.0, here.1 + 2, here.2),
                ]
                .iter()
                .all(|c| !self.world.is_solid(c.0, c.1, c.2))
            {
                // one block it may not dig (water behind it) and room over it: up onto it
                None
            } else if self.world.is_solid(head.0, head.1, head.2) {
                Some(head)
            } else if self.world.is_solid(feet.0, feet.1, feet.2) {
                Some(feet)
            } else {
                None
            };
            let step_shut = (to_break.is_none() && target[1] > here.1)
                .then(|| step_up_shut(&self.world, here, feet))
                .flatten();
            let under = (here.0, here.1 - 1, here.2);
            let wet_under = (ahead_x, ahead_z) == (0, 0)
                && target[1] < here.1
                && self.active_lease.is_some()
                && self.world.is_solid(under.0, under.1, under.2)
                && self
                    .world
                    .touches_fluid_side_or_top(under.0, under.1, under.2);
            if let Some(block_pos) = to_break {
                // wet only from the water it stands in, which it cannot block off: it stood there for 45 s
                self.wade = Some(block_pos)
                    .filter(|&b| only_own_water(&self.world, self.pose.block_pos(), b));
                let r = self.drive_break(tx_wire, block_pos).await;
                self.wade = None;
                let r = r?;
                branch = format!("carve {block_pos:?} {r:?}");
                if matches!(r, DigResult::Wet) {
                    // not with the water behind it: that blocked off first (it stood before the block until it gave up)
                    let dry = self.dry_off(tx_wire, block_pos).await?;
                    branch = format!("dry_off {block_pos:?} {dry:?}");
                }
            } else if let Some(shut) = step_shut {
                // the step up needs a block away that it may not dig (lava behind it): it stepped at it for 95 s. Up on a
                // block of its own, or what runs in behind it blocked off
                let cell = self.pillar_target_cell(here.0, here.2);
                let open = !self.world.is_solid(here.0, here.1 + 2, here.2) && cell.1 >= here.1 - 1;
                let r = if open && self.inv.has_placeable_block(None) {
                    self.try_place_block(tx_wire, cell, None).await?
                } else {
                    PlaceOutcome::NoBlocks
                };
                branch = format!("over {shut:?} {r:?}");
                if matches!(r, PlaceOutcome::Placed) {
                    self.pillar_cells.insert(cell);
                } else if !matches!(r, PlaceOutcome::NeedJumpWait | PlaceOutcome::Cooldown) {
                    branch = format!("dry_off {shut:?} {:?}", self.dry_off(tx_wire, shut).await?);
                }
            } else if wet_under {
                branch = format!(
                    "dry_off {under:?} {:?}",
                    self.dry_off(tx_wire, under).await?
                );
            } else if !self.stepper.on_ground && !self.stepper.in_water {
                // mid-jump the feet read a block high, and a step "one up" from there is two: wait to land
                branch = "step_in airborne".to_string();
            } else if (ahead_x, ahead_z) == (0, 0)
                && target[1] < here.1
                && self.survives_dig_down(here)
            {
                // on its own pillar over the dug-out area, the target right below: ride it down even when that
                // leaves a drop of 4 or more (terrain_clear stood there until the time ran out)
                self.stepper.clear_path();
                let r = self
                    .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                    .await?;
                branch = format!("drop_down {r:?}");
            } else if !self.stepper.has_path() && (ahead_x != 0 || ahead_z != 0) {
                // carved through: step into it (a tunnel toward a buried target goes on from there), or up
                // onto the block ahead when only that is left
                let step = if self.world.is_solid(feet.0, feet.1, feet.2) {
                    (feet.0, feet.1 + 1, feet.2)
                } else {
                    feet
                };
                // never off a ledge: ground at most 3 below the step (at a tower's edge the step past it
                // was 30 blocks of air)
                let floor_near = (1..=4).any(|d| self.world.is_solid(step.0, step.1 - d, step.2));
                // a longer drop when the fall leaves 6 health or more (fall damage is the height less 3): on a
                // leftover block of a tall tower every way was a ledge and the bot stood until the timeout
                let floor = (1..=24).find(|&d| {
                    self.world.is_solid(step.0, step.1 - d, step.2)
                        || self.world.is_fluid(step.0, step.1 - d, step.2)
                });
                let survivable = floor.is_some_and(|d| {
                    let landing = (step.0, step.1 - d, step.2);
                    !self.world.is_lava(landing.0, landing.1, landing.2)
                        && !self.world.is_lava(landing.0, landing.1 + 1, landing.2)
                        && (self.world.is_water(landing.0, landing.1, landing.2)
                            || f64::from(d - 1 - 3) <= f64::from(self.health) - 6.0)
                });
                // never into lava, nor onto it: a bot climbed out of a shaft through the lava it had just left, for good
                // (its own cell, the head's, or the first cell under it that is not air)
                let under = (1..=4).map(|d| (step.0, step.1 - d, step.2)).find(|c| {
                    self.world.is_solid(c.0, c.1, c.2) || self.world.is_fluid(c.0, c.1, c.2)
                });
                let lava = [Some(step), Some((step.0, step.1 + 1, step.2)), under]
                    .into_iter()
                    .flatten()
                    .find(|c| self.world.is_lava(c.0, c.1, c.2));
                if let Some(c) = lava {
                    let r = self.try_place_block(tx_wire, c, None).await?;
                    self.world.own_placed.remove(&c);
                    branch = format!("plug_lava {c:?} {r:?}");
                    // deep in a shaft with nothing beside it to hold a block: a floor over it, on from the one it stands on
                    // (four bots stood in their tunnel before one until the time ran out)
                    let floor = (step.0, step.1 - 1, step.2);
                    if !matches!(r, PlaceOutcome::Placed | PlaceOutcome::Cooldown) && floor != c {
                        let r = self.try_place_block(tx_wire, floor, None).await?;
                        branch = format!("cover_lava {floor:?} {r:?}");
                    }
                } else if floor_near || survivable {
                    branch = format!("step_in {step:?}");
                    self.stepper.set_path(vec![step]);
                    self.path_target = None;
                } else if dig_down_safe(&self.world, here) {
                    // on top of its own pillar with nothing left to bridge with: ride it down (that gives the
                    // blocks back), the way goes on from the ground
                    let r = self
                        .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                        .await?;
                    branch = format!("ledge_down {r:?}");
                } else {
                    // no floor, no safe way down and no other way tried: a floor block there, stepped on next (dug out of
                    // the ground over a deep pit, a bot stood on its ledge for the whole 5 minutes)
                    let floor = (step.0, step.1 - 1, step.2);
                    let r = self.try_place_block(tx_wire, floor, None).await?;
                    if matches!(r, PlaceOutcome::Placed) {
                        self.bridge_step = Some((floor, self.tick_num + 60));
                    }
                    branch = format!("step_in ledge {step:?} {r:?}");
                }
            } else {
                branch = format!("carve_nothing head={head:?} feet={feet:?}");
            }
        }
        if self.tick_num % 100 == 0 || self.trace {
            crate::ledger::emit(
                json!({"event":"unstick","worker":self.name,"target":target,"here":[here.0,here.1,here.2],
                    "pillar":allow_pillar,"bridge":allow_bridge,"blocks":self.inv.has_placeable_block(None),
                    "branch":branch}),
            );
        }
        Ok(())
    }

    /// Debug: the blocks a finished clear leaves in its area, and why.
    fn log_left_in_area(&self, boxes: &[Box3], excluded: &[Box3]) {
        let skipped = self.active_suite.as_ref().map(|s| &s.skipped);
        let mut left = Vec::new();
        for b in boxes {
            for y in b.y..=b.top {
                for z in b.z..=b.south {
                    for x in b.x..=b.east {
                        if in_any_box(excluded, x, y, z) {
                            continue;
                        }
                        let why = match self.world.get_block(x, y, z) {
                            None => "unloaded",
                            Some(st) => {
                                let info = registry::block_info(st);
                                if info.is_air() || info.is_fluid() {
                                    continue;
                                }
                                if skipped.is_some_and(|s| s.contains(&(x, y, z))) {
                                    "skipped"
                                } else if self.world.touches_fluid_side_or_top(x, y, z) {
                                    "wet"
                                } else if !(y == b.top || is_exposed(&self.world, x, y, z)) {
                                    "buried"
                                } else {
                                    "?"
                                }
                            }
                        };
                        if left.len() < 12 {
                            left.push(json!({"at":[x,y,z],"block":self.world.block_name(x,y,z),"why":why}));
                        }
                    }
                }
            }
        }
        if !left.is_empty() {
            crate::ledger::emit(json!({"event":"area_left","worker":self.name,
                    "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),"left":left}));
        }
    }

    fn log_skip(&self, target: (i32, i32, i32), why: &str) {
        crate::ledger::emit(
            json!({"event":"skip","worker":self.name,"target":[target.0,target.1,target.2],"why":why,
                "block":self.world.block_name(target.0,target.1,target.2),
                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone())}),
        );
    }

    /// A tick spent waiting for the server's answer is no tick without getting closer. With 512 bots the wait took longer
    /// than the 5 s after which a bot counts as stuck, and it dug down where it stood, in ground outside the job.
    fn hold_stall_clocks(&mut self) {
        let now = self.tick_num;
        self.moved_at.1 = (self.moved_at.1 + 1).min(now);
        if let Some(c) = &mut self.chase {
            c.2 = (c.2 + 1).min(now);
        }
        if let Some(since) = &mut self.fallback_path_since {
            *since = (*since + 1).min(now);
        }
    }

    /// Ticks since we last got 0.5 closer to `key` (a dig target, or an item id); `dist` is how far it is now.
    fn stall_ticks(&mut self, key: (i32, i32, i32), dist: f64) -> u64 {
        let since = match self.chase {
            Some((t, best, since)) if t == key => {
                if dist < best - 0.5 {
                    self.chase = Some((key, dist, self.tick_num));
                    self.tick_num
                } else {
                    since
                }
            }
            _ => {
                self.chase = Some((key, dist, self.tick_num));
                self.tick_num
            }
        };
        self.tick_num.saturating_sub(since)
    }

    /// Get within reach of a dig target out of reach: walk, and pillar when it is high above.
    /// No closer for 5 s: to the foot of a target off to the side (until 15 s), else goto's fallbacks (dig
    /// down, carve steps, pillar, bridge) toward it. No closer for 22.5 s: return true, the caller skips it
    /// (a clear step retries its skipped blocks once at the end).
    async fn chase_out_of_reach(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
    ) -> Result<bool> {
        let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
        let dist = ((f64::from(target.0) + 0.5 - eye[0]).powi(2)
            + (f64::from(target.1) + 0.5 - eye[1]).powi(2)
            + (f64::from(target.2) + 0.5 - eye[2]).powi(2))
        .sqrt();
        // a pillar jump lifts the eye closer: counted as progress it reset the stall count, and at the top
        // of the jump the chase was back to walking, so the block was never placed (clear_tall 10 high
        // timed out with 'pillar NeedJumpWait' every ~118 ticks). In the air the count stands; landed on
        // the new block the bot is a block higher, which is progress (held throughout, a 10-high pillar ran
        // past the give-up and the rim of the 64-bot trench was skipped bot after bot)
        let pillaring = self.tick_num < self.pillar_jump_until + 20;
        let stalled = match self.chase {
            Some((key, _, since)) if pillaring && key == target && !self.stepper.on_ground => {
                self.tick_num.saturating_sub(since)
            }
            _ => self.stall_ticks(target, dist),
        };
        self.expire_fallback_path();
        if stalled > 450 {
            self.chase = None;
            self.stepper.clear_path();
            return Ok(true);
        }
        // a pillar under way goes on at once (after each block the stall count starts again)
        // (the placement ends the jump's hold: without pillar_next_until every block waited 100 ticks for the
        // stall again, and a pillar 9 high took 45 s)
        let more =
            self.tick_num < self.pillar_next_until && target.1 >= self.grounded_block_pos().1 + 2;
        let pillar_on = (pillaring || more) && self.chase.is_some_and(|c| c.0 == target);
        // A bridge block in the area to clear is itself the nearest block to mine: the bot mined it before
        // stepping on, and placed it again, until the give-up (clear_tall, five times 22 s). So on it goes first.
        let bridging = self
            .bridge_step
            .filter(|b| self.tick_num < b.1 && self.chase.is_some_and(|c| c.0 == target));
        if let Some((c, _)) = bridging {
            let on = (c.0, c.1 + 1, c.2);
            if self.stepper.has_path() {
                return Ok(false);
            }
            if self.grounded_block_pos() != on {
                if self.world.is_solid(c.0, c.1, c.2) {
                    self.stepper.set_path(vec![on]);
                    self.path_target = None;
                }
                return Ok(false);
            }
        }
        // (standing with no way to walk, 15 ticks are enough: a tunnel to an ore took 5 s of standing per block)
        let no_way = stalled > 15 && self.stepper.on_ground && self.tick_num > self.busy_tick + 15;
        if stalled > 100 || no_way || pillar_on || bridging.is_some() {
            // a path the fallbacks set (path_target None) is walked out; a walk path that got no closer is dropped
            if self.stepper.has_path() && self.path_target.is_none() {
                return Ok(false);
            }
            let here = self.grounded_block_pos();
            let overhead = (target.0 - here.0).abs() <= 2 && (target.2 - here.2).abs() <= 2;
            // a target up to 5.5 off sideways and 2 or more above: a pillar where the bot stands lifts the
            // eye level with it, in reach (across the pit the job dug, with no way round, the bot stood
            // at the ledge until the skip)
            let horiz = (f64::from(target.0) + 0.5 - self.pose.xyz[0])
                .hypot(f64::from(target.2) + 0.5 - self.pose.xyz[2]);
            // (5.5: the 64-bot trench ended with bots 4.5 off and 5 under the last surface blocks)
            let climb = overhead || (horiz <= 5.5 && target.1 >= here.1 + 2);
            if !climb && stalled <= 300 {
                // a target on a cliff top: go to its foot first (within 2 sideways), from there the
                // pillar reaches it. Only the pillar fallback needs that, and only when walking failed.
                if let Some(foot) = self.foot_of(target) {
                    if self.stepper.has_path() && self.path_target == Some(foot) {
                        return Ok(false);
                    }
                    if self.walk_toward_exact(foot) || self.stepper.has_path() {
                        return Ok(false);
                    }
                }
            }
            self.stepper.clear_path();
            self.path_target = None;
            // the feet one below a dig target reach it: a target at head height is tunnelled to straight.
            // A pillar only for a target about overhead or near and above: one far off leaves a scaffold
            // in the area that the clear mines again, and the bot pillars and mines in a loop
            // no bridging in lease work: the gap is the pit the job dug, and every bridge block lands in
            // the area to clear again (the 64-bot trench placed hundreds and its solid count rose)
            // Nor over a drop of a few blocks: stepping down leads to the target's foot. The bridge block in a
            // half-dug pit was mined again as part of the area before the bot stood on it, and placed again,
            // until the give-up left the target standing (stairs_pit, one stone high on the wall)
            let (ax, az) = (
                here.0 + (target.0 - here.0).signum(),
                here.2 + (target.2 - here.2).signum(),
            );
            let short_drop = (2..=4).any(|d| self.world.is_solid(ax, here.1 - d, az));
            // (in a tunnel a cave may cross the floor: the way over it is not in the section)
            let over_cave = self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.tunnel.is_some() && !in_any_box(&l.boxes, ax, here.1 - 1, az));
            let bridge = over_cave || self.active_lease.is_none() && !short_drop;
            self.unstick_toward(tx_wire, [target.0, target.1 - 1, target.2], climb, bridge)
                .await?;
            return Ok(false);
        }
        let reached = self.walk_toward(target);
        let here = self.pose.block_pos();
        let cell = self.pillar_target_cell(here.0, here.2);
        let overhead = (target.0 - here.0).abs() <= 2 && (target.2 - here.2).abs() <= 2;
        if !reached && overhead && target.1 > cell.1 + 3 && self.inv.has_placeable_block(None) {
            let _ = self.try_place_block(tx_wire, cell, None).await?;
        }
        Ok(false)
    }

    /// A target at any height: ahead at the bot's own level, or a step up where the way ahead is one. Aimed at the
    /// start's height, a bot in a valley pillared up to it and stood on the pillar, out of blocks, for good.
    fn level_target(&self, target: [i32; 3]) -> [i32; 3] {
        let here = self.grounded_block_pos();
        let ahead = (
            here.0 + (target[0] - here.0).signum(),
            here.2 + (target[2] - here.2).signum(),
        );
        let solid = |y: i32| self.world.is_solid(ahead.0, y, ahead.1);
        let step = solid(here.1) && !solid(here.1 + 1) && !solid(here.1 + 2);
        // over a gap the blocks do not span: down here instead of out on a bridge that ends in the air (a cliff over a
        // valley, 62 blocks out and the last one placed: terrain_nav stood there until the time ran out)
        if !step
            && blocks_to_cross(&self.world, here, target)
                .is_some_and(|n| n > self.inv.count_placeable())
        {
            return [target[0], here.1 - 6, target[2]];
        }
        [target[0], here.1 + i32::from(step), target[2]]
    }

    /// No way on toward a goto's goal: before it digs or climbs down, one wide search for a whole way on foot, back over
    /// its own bridge and round a valley if need be. Four at most per goto, 10 s apart.
    fn find_detour(&mut self, goal: (i32, i32, i32), any_y: bool) -> bool {
        let now = self.tick_num;
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if s.detours >= 4 || now < s.detour_after {
            return false;
        }
        s.detour_after = now + 200;
        s.detours += 1;
        let there = |x: i32, y: i32, z: i32| (x, z) == (goal.0, goal.2) && (any_y || y == goal.1);
        let far = |x: i32, y: i32, z: i32| {
            ((x - goal.0).abs() + (z - goal.2).abs()) * 10
                + if any_y { 0 } else { (y - goal.1).abs() * 10 }
        };
        let way = movement::find_path(&self.world, start, there, far, DETOUR_NODES)
            .filter(|p| p.last().is_some_and(|c| there(c.0, c.1, c.2)));
        crate::ledger::emit(
            json!({"event":"detour","worker":self.name,"from":start,"to":goal,"steps":way.as_ref().map(Vec::len)}),
        );
        let Some(p) = way else { return false };
        self.stepper.set_path(p);
        self.path_target = Some(goal);
        self.active_suite.as_mut().unwrap().detour = true;
        true
    }

    fn walk_toward_exact(&mut self, goal: (i32, i32, i32)) -> bool {
        self.walk_to(goal, false)
    }

    /// Path to the goal cell, or with `any_y` to its column at any height.
    fn walk_to(&mut self, goal: (i32, i32, i32), any_y: bool) -> bool {
        let _t = crate::prof::EXACT.time();
        if self.stepper.has_path() && self.path_target == Some(goal) {
            return true;
        }
        if self.path_target == Some(goal) && self.tick_num < self.repath_cooldown_until {
            return false;
        }
        self.path_target = Some(goal);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        if let Some(p) = movement::find_path(
            &self.world,
            start,
            |x, y, z| (x, z) == (goal.0, goal.2) && (any_y || y == goal.1),
            |x, y, z| {
                let up = (y - goal.1).abs();
                ((x - goal.0).abs() + (z - goal.2).abs()) * 10 + if any_y { up } else { up * 10 }
            },
            path_budget(start, goal, 35_000),
        ) {
            let reached = p
                .last()
                .is_some_and(|c| (c.0, c.2) == (goal.0, goal.2) && (any_y || c.1 == goal.1));
            if !p.is_empty() {
                self.stepper.set_path(p);
            }
            if !reached {
                self.repath_cooldown_until = self.tick_num + 6;
            }
            return reached;
        }
        self.repath_cooldown_until = self.tick_num + 6;
        false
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

    /// (a mark 100 ticks old is lost, with all before it)
    fn marked(&mut self, seq: i32, tick: u64) {
        while self.marks.front().is_some_and(|m| tick > m.2 + 100) {
            self.marks.pop_front();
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
    started: u64,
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

fn pillar_target_cell(world: &World, y_hint: i32, x: i32, z: i32) -> (i32, i32, i32) {
    let mut y = y_hint;
    while y > -64 && !world.is_solid(x, y - 1, z) {
        y -= 1;
    }
    (x, y, z)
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

/// How high to aim for a far place: over the ground there and the ground over the bot (out of a cave it is in).
fn over_ground(world: &World, me: (i32, i32, i32), to: (i32, i32, i32)) -> i32 {
    let ground = |c: (i32, i32, i32)| {
        let y = (c.1..320)
            .rev()
            .find(|&y| world.is_solid(c.0, y, c.2) || world.is_fluid(c.0, y, c.2))?;
        // (the Nether's roof is no ground)
        (world.block_name(c.0, y, c.2) != Some("bedrock")).then_some(y + 1)
    };
    ground(to)
        .unwrap_or(to.1)
        .max(ground(me).unwrap_or(me.1))
        .max(me.1)
}

/// The health at which `would_fall` allows only a fall that does not hurt.
const NO_HARM: f32 = 6.0;

/// A player standing at `p` has nothing but `c` under it, and more than 3 to fall without.
fn would_fall(world: &World, p: [f64; 3], c: (i32, i32, i32), health: f32) -> bool {
    let y = (p[1] - 0.01).floor() as i32;
    if y != c.1 || p[1] - f64::from(c.1 + 1) > 0.3 {
        return false;
    }
    let span = |v: f64| (v - 0.3).floor() as i32..=(v + 0.299).floor() as i32;
    let under: Vec<(i32, i32)> = span(p[0])
        .flat_map(|x| span(p[2]).map(move |z| (x, z)))
        .collect();
    if !under.contains(&(c.0, c.2))
        || under
            .iter()
            .any(|&(x, z)| (x, z) != (c.0, c.2) && world.is_solid(x, y, z))
    {
        return false;
    }
    // (a fall it gets over with 3 hearts left is taken: a bot waited for work on one block 11 up, and two in a row stood two
    // minutes each before that last block of their section)
    let far = 3 + (health - 6.0).max(0.0) as i32;
    !under.iter().any(|&(x, z)| {
        (1..=far).any(|d| world.is_solid(x, y - d, z))
            || (1..=30)
                .find(|&d| !world.is_passable(x, y - d, z) || world.is_fluid(x, y - d, z))
                .is_some_and(|d| world.is_fluid(x, y - d, z))
    })
}

/// `c` is below a bot that is in the air, or whose floor it has just dug: many digs go out in one tick, and the bot is only
/// moved after them. (All 40 blocks of a pillar went that way in one tick.)
fn dug_from_under(world: &World, p: [f64; 3], c: (i32, i32, i32), on_ground: bool) -> bool {
    let y = (p[1] - 0.01).floor() as i32;
    let span = |v: f64| (v - 0.3).floor() as i32..=(v + 0.299).floor() as i32;
    let under: Vec<(i32, i32)> = span(p[0])
        .flat_map(|x| span(p[2]).map(move |z| (x, z)))
        .collect();
    under.contains(&(c.0, c.2))
        && c.1 <= y
        && (!on_ground || !under.iter().any(|&(x, z)| world.is_solid(x, y, z)))
}

/// A player standing at `p` has its body in the cell.
fn stands_in(p: [f64; 3], c: (i32, i32, i32)) -> bool {
    let near = |v: f64, lo: i32| v + 0.3 > f64::from(lo) && v - 0.3 < f64::from(lo + 1);
    near(p[0], c.0) && near(p[2], c.2) && p[1] < f64::from(c.1 + 1) && p[1] + 1.8 > f64::from(c.1)
}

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

/// The steps from `end` to the `pick`th (round and round) of the cells within reach of the chest that `end` connects to.
fn way_to_own_place(
    world: &World,
    end: (i32, i32, i32),
    chest: (i32, i32, i32),
    pick: usize,
) -> Vec<(i32, i32, i32)> {
    let reach = |c: (i32, i32, i32)| {
        let (dx, dy, dz) = (
            f64::from(c.0 - chest.0),
            f64::from(c.1 - chest.1) + 1.12,
            f64::from(c.2 - chest.2),
        );
        dx * dx + dy * dy + dz * dz <= 3.7 * 3.7 && (c.0, c.2) != (chest.0, chest.2)
    };
    if !reach(end) {
        return Vec::new();
    }
    // (cell, the index it was reached from)
    let mut cells = vec![(end, 0usize)];
    let mut i = 0;
    while i < cells.len() {
        let at = cells[i].0;
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let c = (at.0 + dx, at.1, at.2 + dz);
            if reach(c)
                && !cells.iter().any(|(o, _)| *o == c)
                && movement::is_standable_dry(world, c.0, c.1, c.2)
            {
                cells.push((c, i));
            }
        }
        i += 1;
    }
    let mut at = pick % cells.len();
    let mut way = Vec::new();
    while at != 0 {
        way.push(cells[at].0);
        at = cells[at].1;
    }
    way.reverse();
    way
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

fn in_any_box(boxes: &[Box3], x: i32, y: i32, z: i32) -> bool {
    boxes
        .iter()
        .any(|b| x >= b.x && x <= b.east && y >= b.y && y <= b.top && z >= b.z && z <= b.south)
}

fn is_exposed(world: &World, x: i32, y: i32, z: i32) -> bool {
    [
        (0, 1, 0),
        (1, 0, 0),
        (-1, 0, 0),
        (0, 0, 1),
        (0, 0, -1),
        (0, -1, 0),
    ]
    .into_iter()
    .any(|(dx, dy, dz)| world.is_passable(x + dx, y + dy, z + dz))
}

#[allow(clippy::type_complexity)]
/// Distance from a point to the nearest point of a block's cube.
fn dist_to_block(px: f64, py: f64, pz: f64, bx: i32, by: i32, bz: i32) -> f64 {
    let axis = |p: f64, b: i32| {
        let lo = f64::from(b);
        if p < lo {
            lo - p
        } else if p > lo + 1.0 {
            p - lo - 1.0
        } else {
            0.0
        }
    };
    (axis(px, bx).powi(2) + axis(py, by).powi(2) + axis(pz, bz).powi(2)).sqrt()
}

fn pick_clear_target(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    lease_guard: Option<(&Assignment, &WorkWorld, &str, i64, i64, &[Lock])>,
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    allow_wet_adjacent: bool,
    stick: Option<(i32, i32, i32)>,
    held_ok: &dyn Fn(u32) -> bool,
    layers: bool,
) -> Option<(i32, i32, i32)> {
    let _t = crate::prof::PICK.time();
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let feet = pose.block_pos();
    let cands = clear_candidates(
        world,
        boxes,
        excluded,
        lease_guard,
        skipped,
        allow_wet_adjacent,
    );
    pick_from_candidates(
        world, boxes, excluded, &cands, pose, stick, px, py, pz, feet, held_ok, layers,
    )
    .map(|(pos, in_reach, stick_ok)| {
        if stick_ok && !in_reach {
            stick.unwrap()
        } else {
            pos
        }
    })
}

/// What can be dug in the boxes now is all the bot's own. A block beside a fluid does not count, as it does not when the
/// next one is picked: it waits until the fluid is closed. (Counted here only, one such block sent a bot up a tower to its
/// old blocks over the section, and at the top down again to dig the tower's foot, for 13 minutes: S1 End Portal)
fn only_own_dry(
    world: &World,
    boxes: &[Box3],
    skipped: &HashSet<(i32, i32, i32)>,
    own: &HashSet<(i32, i32, i32)>,
) -> bool {
    clear_candidates(world, boxes, &[], None, skipped, false)
        .iter()
        .all(|c| own.contains(&(c.0, c.1, c.2)))
}

/// The blocks a clear may mine next: exposed area blocks (not air, fluid or unbreakable, not skipped, not
/// excluded, permitted by the lease), with the bottom of their box.
#[allow(clippy::type_complexity)]
fn clear_candidates(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    lease_guard: Option<(&Assignment, &WorkWorld, &str, i64, i64, &[Lock])>,
    skipped: &HashSet<(i32, i32, i32)>,
    allow_wet_adjacent: bool,
) -> Vec<(i32, i32, i32, i32)> {
    let mut cands: Vec<(i32, i32, i32, i32)> = Vec::new();

    for b in boxes {
        for y in (b.y..=b.top).rev() {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) || in_any_box(excluded, x, y, z) {
                        continue;
                    }
                    let Some(state) = world.get_block(x, y, z) else {
                        continue;
                    };
                    let info = registry::block_info(state);
                    if info.is_air()
                        || info.is_fluid()
                        || info.is_unbreakable()
                        || world.is_kept(x, y, z)
                    {
                        continue;
                    }
                    if !allow_wet_adjacent && world.touches_fluid_side_or_top(x, y, z) {
                        continue;
                    }
                    if let Some((assignment, work_world, chunk_key, epoch, now_millis, locks)) =
                        lease_guard
                    {
                        if !assignment.permits(
                            work_world,
                            chunk_key,
                            epoch,
                            now_millis,
                            Action::Break,
                            x,
                            y,
                            z,
                            locks,
                        ) {
                            continue;
                        }
                    }
                    let exposed = y == b.top || is_exposed(world, x, y, z);
                    if !exposed {
                        continue;
                    }
                    cands.push((x, y, z, b.y));
                }
            }
        }
    }
    cands
}

/// How deep the clear may dig now: three layers at a time from the highest block left within 16, also from beside
/// it (up first, then down). Digging all in reach,
/// a bot sank into its own crater within a tick or two, and what was left stood over it, to be dug from jumps at a
/// fifth of the speed (32 x 3 x 32 took 4 s, 32 x 8 x 32 took 134 s and now 16). MANHATTAN_LAYERS=0 digs as before, 1 lets a
/// bot at the foot dig from there.
fn layer_floor(cands: &[(i32, i32, i32, i32)], feet: (i32, i32, i32)) -> i32 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        std::env::var("MANHATTAN_LAYERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2)
    });
    let high = cands
        .iter()
        .filter(|c| (c.0 - feet.0).abs() <= 16 && (c.2 - feet.2).abs() <= 16)
        .map(|c| c.1)
        .max();
    match (mode, high) {
        (1, Some(h)) => (h - 2).min(feet.1),
        (2, Some(h)) => h - 2,
        _ => i32::MIN,
    }
}

/// The best of the candidates, whether it is in reach, and whether `stick` was among them.
#[allow(clippy::too_many_arguments)]
fn pick_from_candidates(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    cands: &[(i32, i32, i32, i32)],
    _pose: &Pose,
    stick: Option<(i32, i32, i32)>,
    px: f64,
    py: f64,
    pz: f64,
    feet: (i32, i32, i32),
    held_ok: &dyn Fn(u32) -> bool,
    layers: bool,
) -> Option<((i32, i32, i32), bool, bool)> {
    // blocks for the tool in the hand first: the server applies another one only a tick later, and in mixed ground the
    // bot changed between pickaxe and shovel at every other block (4 times as slow as plain stone)
    let mut known: Vec<(u32, bool)> = Vec::new();
    let mut best_score = f64::MAX;
    let mut best_pos = None;
    let mut best_in_reach = false;
    let mut stick_ok = false;
    // the highest area block within 5 sideways: while one 3 or more above the feet remains, digging below
    // the feet sinks the bot into a pit with that rim out of reach above it (the 64-bot trench left bots
    // in pits under the surface layer, chasing it until the skip)
    let rim = cands
        .iter()
        .filter(|c| (c.0 - feet.0).abs() <= 5 && (c.2 - feet.2).abs() <= 5)
        .map(|c| c.1)
        .max();
    let rim_above = rim.is_some_and(|r| r >= feet.1 + 3);
    let layer = if layers {
        layer_floor(cands, feet)
    } else {
        i32::MIN
    };
    for &(x, y, z, b_y) in cands {
        let d2 = (f64::from(x) + 0.5 - px).powi(2)
            + (f64::from(y) + 0.5 - py).powi(2)
            + (f64::from(z) + 0.5 - pz).powi(2);
        // the block we stand on last: mined while pillaring under a target above, it was the
        // scaffold just placed, and the bot placed and mined it in a loop
        let feet_penalty = if x == feet.0 && z == feet.2 && y == feet.1 - 1 {
            1000.0
        } else if x == feet.0 && z == feet.2 && y <= feet.1 {
            25.0
        } else {
            0.0
        };
        let in_reach = dist_to_block(px, py, pz, x, y, z) <= dig_reach();
        let reach_bonus = if in_reach { -100.0 } else { 0.0 };
        let tool_penalty = match world.get_block(x, y, z) {
            Some(state) if in_reach => {
                let ok = known
                    .iter()
                    .find(|k| k.0 == state)
                    .map(|k| k.1)
                    .unwrap_or_else(|| {
                        known.push((state, held_ok(state)));
                        known[known.len() - 1].1
                    });
                if ok { 0.0 } else { 45.0 }
            }
            _ => 0.0,
        };
        if stick == Some((x, y, z)) {
            stick_ok = true;
        }
        // top-down: a block with an area block over it that is in reach leaves an overhang when
        // mined first, which ends out of reach; take the one on top first. (A tower taller than
        // reach is mined from below.)
        let covered = world.is_solid(x, y + 1, z)
            && dist_to_block(px, py, pz, x, y + 1, z) <= dig_reach() - 0.1
            && in_any_box(boxes, x, y + 1, z)
            && !in_any_box(excluded, x, y + 1, z);
        let cover_penalty = if covered { 200.0 } else { 0.0 };
        let sink_penalty = if y < layer {
            600.0
        } else if rim_above && y < feet.1 {
            150.0
        } else {
            0.0
        };
        let score = d2 + feet_penalty + reach_bonus + tool_penalty + cover_penalty + sink_penalty
            - f64::from(y - b_y) * 3.5;
        if score < best_score - 1e-6
            || ((score - best_score).abs() <= 1e-6 && Some((x, y, z)) < best_pos)
        {
            best_score = score;
            best_pos = Some((x, y, z));
            best_in_reach = in_reach;
        }
    }
    // Out of reach, the best one changes as the bot moves: keep the one being chased (a new path every
    // tick is no walking at all) unless one in reach turns up
    best_pos.map(|p| (p, best_in_reach, stick_ok))
}

/// A walk to the nearest cell from which one of `cands` is in reach (eye within 4.3 of the block), or None.
/// The clear's pick goes for the best block and the walk planner for that one block; in a half-dug pit the
/// best block is mostly on a rim no walk leads to, and the bot stood 5-20 s in the stall fallbacks for
/// each one (4-bot trench: 97% of the samples had the target out of reach).
/// With `pillar` > 0 a cell also counts when a pillar of up to that many blocks there (headroom clear)
/// lifts the eye into reach of one: the chase pillars from there (a rim 5-6 off and 2-4 up, beside a pit,
/// had no cell in reach and the bot spent the stall fallbacks on it).
fn find_reach_spot_path(
    world: &World,
    start: (i32, i32, i32),
    cands: &[(i32, i32, i32, i32)],
    max_nodes: usize,
    pillar: i32,
) -> Option<(Vec<(i32, i32, i32)>, (i32, i32, i32))> {
    let _t = crate::prof::REACH.time();
    let all: crate::fasthash::FxHashSet<(i32, i32, i32)> =
        cands.iter().map(|c| (c.0, c.1, c.2)).collect();
    // a block with a candidate on top is taken after that one (the pick's top-down rule): not a goal
    let set: crate::fasthash::FxHashSet<(i32, i32, i32)> = all
        .iter()
        .copied()
        .filter(|c| !all.contains(&(c.0, c.1 + 1, c.2)))
        .collect();
    if set.is_empty() {
        return None;
    }
    let mut offs: Vec<(i32, i32, i32)> = Vec::new();
    for dy in -4..=6 {
        for dz in -5..=5 {
            for dx in -5..=5 {
                if dist_to_block(0.5, 1.62, 0.5, dx, dy, dz) <= 4.3 {
                    offs.push((dx, dy, dz));
                }
            }
        }
    }
    // the cells whose eye reaches a candidate, built once: the goal test is a few lookups per node (testing
    // every offset at every node made one search ~60 ms, 45 s of path time a minute with 16 bots)
    // eye cell -> the highest candidate it reaches (the pick's top-down order)
    let mut reach: crate::fasthash::FxHashMap<(i32, i32, i32), (i32, i32, i32)> =
        crate::fasthash::FxHashMap::default();
    for c in &set {
        for &(dx, dy, dz) in &offs {
            // not the block under the feet: mined, the bot drops and the spot is gone
            if dx == 0 && dz == 0 && dy == -1 {
                continue;
            }
            let e = reach.entry((c.0 - dx, c.1 - dy, c.2 - dz)).or_insert(*c);
            if (c.1, *c) > (e.1, *e) {
                *e = *c;
            }
        }
    }
    let goal_k = |x: i32, y: i32, z: i32| -> Option<i32> {
        if reach.contains_key(&(x, y, z)) {
            return Some(0);
        }
        (1..=pillar).find(|&k| {
            reach.contains_key(&(x, y + k, z))
                // headroom for the pillar: k blocks under the feet, the player's two cells over them
                && (1..=k + 1).all(|j| !world.is_solid(x, y + j, z))
                && !world.is_fluid(x, y, z)
                && !world.is_fluid(x, y + k, z)
        })
    };
    let goal = |x: i32, y: i32, z: i32| goal_k(x, y, z).is_some();
    let p = movement::find_path(world, start, goal, |_, _, _| 0, max_nodes)?;
    let end = p.last().copied().unwrap_or(start);
    let k = goal_k(end.0, end.1, end.2)?;
    let cand = *reach.get(&(end.0, end.1 + k, end.2))?;
    Some((p, cand))
}

/// Lava within 4 blocks beside or over the boxes: it may yet run into them.
fn lava_near(world: &World, boxes: &[Box3]) -> bool {
    boxes.iter().any(|b| {
        (b.y..=b.top + 2).any(|y| {
            (b.z - 4..=b.south + 4).any(|z| (b.x - 4..=b.east + 4).any(|x| world.is_lava(x, y, z)))
        })
    })
}

fn pick_seal_plug_cell(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    attempted: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let pz = pose.xyz[2];
    let mut best_d2 = f64::MAX;
    let mut best = None;

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if in_any_box(excluded, x, y, z) {
                        continue;
                    }
                    if world.is_fluid(x, y, z)
                        && !attempted.contains(&(x, y, z))
                        && world.find_place_support(x, y, z).is_some()
                    {
                        let d2 =
                            (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best = Some((x, y, z));
                        }
                    }
                    if world.is_solid(x, y, z) {
                        for fcell in world.adjacent_fluid_cells(x, y, z) {
                            if !attempted.contains(&fcell)
                                && world
                                    .find_place_support(fcell.0, fcell.1, fcell.2)
                                    .is_some()
                            {
                                let d2 = (f64::from(fcell.0) + 0.5 - px).powi(2)
                                    + (f64::from(fcell.2) + 0.5 - pz).powi(2);
                                if d2 < best_d2 {
                                    best_d2 = d2;
                                    best = Some(fcell);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    best
}

/// The fluid cell to fill next while clearing: a fluid cell in the boxes, or one beside a box cell (fluid
/// outside that would run into the cleared area). Sources first, then the nearest; the one being
/// chased is kept while it is still fluid.
fn pick_lease_plug_cell(
    world: &World,
    boxes: &[Box3],
    given_up: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
    near_only: bool,
    upstream: bool,
) -> Option<(i32, i32, i32)> {
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    // (as near as a planned way ends, which is up to the support: measured to the cell and only for the best one, a bot on
    // its pillar beside the lake had nothing to close, dug the pillar as part of the section and began again)
    let held = |c: (i32, i32, i32)| {
        world
            .find_place_support(c.0, c.1, c.2)
            .is_some_and(|(s, _)| {
                !near_only || dist_to_block(eye[0], eye[1], eye[2], s.0, s.1, s.2) <= 4.3
            })
    };
    if let Some(c) = stick {
        if world.leaks(c.0, c.1, c.2) && !given_up.contains(&c) && held(c) {
            return Some(c);
        }
    }
    let (px, py, pz) = (pose.xyz[0], pose.xyz[1], pose.xyz[2]);
    let mut best: Option<(f64, (i32, i32, i32))> = None;
    let mut running: Vec<(i32, i32, i32)> = Vec::new();
    let mut consider = |c: (i32, i32, i32)| {
        if !near_only && world.is_fluid(c.0, c.1, c.2) && !world.is_fluid_source(c.0, c.1, c.2) {
            running.push(c);
        }
        if given_up.contains(&c) || !world.leaks(c.0, c.1, c.2) || !held(c) {
            return;
        }
        let d2 = (f64::from(c.0) + 0.5 - px).powi(2)
            + (f64::from(c.1) + 0.5 - py).powi(2)
            + (f64::from(c.2) + 0.5 - pz).powi(2);
        // the sources first, wherever they are, then the water that falls from one, from the ground up to it: running
        // water comes back as long as its source is there (one bot plugged 300 cells of it again and again for four
        // minutes, 41 sources a few blocks over it)
        let source = world.is_fluid_source(c.0, c.1, c.2);
        let under_source = || {
            (1..=16)
                .take_while(|k| world.is_fluid(c.0, c.1 + k, c.2))
                .any(|k| world.is_fluid_source(c.0, c.1 + k, c.2))
        };
        let score = d2
            - match (near_only, source) {
                (true, true) => 20.0,
                (false, true) => 2e6,
                (false, false) if under_source() => 1e6,
                _ => 0.0,
            };
        if best.is_none_or(|b| score < b.0 || (score == b.0 && c < b.1)) {
            best = Some((score, c));
        }
    };
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    let Some(state) = world.get_block(x, y, z) else {
                        continue;
                    };
                    if registry::block_info(state).is_fluid() && !world.runs_in_tunnel(x, y, z) {
                        consider((x, y, z));
                    }
                    // fluid outside the boxes beside this cell
                    let edge = x == b.x
                        || x == b.east
                        || y == b.y
                        || y == b.top
                        || z == b.z
                        || z == b.south;
                    if edge {
                        for c in world.adjacent_fluid_cells(x, y, z) {
                            if !in_any_box(boxes, c.0, c.1, c.2) {
                                consider(c);
                            }
                        }
                    }
                }
            }
        }
    }
    let at_source = best.is_some_and(|(_, c)| world.is_fluid_source(c.0, c.1, c.2));
    if upstream && !near_only && !at_source {
        if let Some(c) = source_upstream(world, boxes, given_up, pose, running) {
            return Some(c);
        }
    }
    best.map(|b| b.1)
}

/// Whether the only fluid at the sides and the top of a block beside the bot is the water in the bot's own two cells.
/// Never a block of the floor: that would let the water down.
fn only_own_water(world: &World, me: (i32, i32, i32), b: (i32, i32, i32)) -> bool {
    let own = |c: (i32, i32, i32)| (c.0, c.2) == (me.0, me.2) && (0..=1).contains(&(c.1 - me.1));
    b.1 >= me.1
        && [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
            .into_iter()
            .map(|(dx, dy, dz)| (b.0 + dx, b.1 + dy, b.2 + dz))
            .filter(|c| world.is_fluid(c.0, c.1, c.2))
            .all(|c| own(c) && world.is_water(c.0, c.1, c.2))
}

/// The gravel or sand the bot stands in: over its eyes first, then at its feet.
fn buried_in(world: &World, at: [f64; 3]) -> Option<(i32, i32, i32)> {
    let (x, z) = (at[0].floor() as i32, at[2].floor() as i32);
    [at[1] + 1.62, at[1]]
        .into_iter()
        .map(|y| (x, y.floor() as i32, z))
        .find(|c| world.is_solid(c.0, c.1, c.2) && world.is_falling(c.0, c.1, c.2))
}

/// What is in the way of a step up onto the block at `feet`, beside `here`: there, over there, or over its own head.
fn step_up_shut(
    world: &World,
    here: (i32, i32, i32),
    feet: (i32, i32, i32),
) -> Option<(i32, i32, i32)> {
    if !world.is_solid(feet.0, feet.1, feet.2) {
        return None;
    }
    [
        (feet.0, feet.1 + 1, feet.2),
        (feet.0, feet.1 + 2, feet.2),
        (here.0, here.1 + 2, here.2),
    ]
    .into_iter()
    .find(|c| world.is_solid(c.0, c.1, c.2))
}

/// Whether a walk leads to one of these cells.
fn way_to_any(world: &World, start: (i32, i32, i32), cells: &HashSet<(i32, i32, i32)>) -> bool {
    movement::find_path(
        world,
        start,
        |x, y, z| cells.contains(&(x, y, z)),
        |_, _, _| 0,
        8000,
    )
    .is_some_and(|p| cells.contains(p.last().unwrap_or(&start)))
}

/// The way out of the water to the nearest dry cell with ground under it, within 4 blocks of the boxes.
fn shore_path(
    world: &World,
    boxes: &[Box3],
    start: (i32, i32, i32),
) -> Option<Vec<(i32, i32, i32)>> {
    let dry = |x: i32, y: i32, z: i32| {
        near_boxes(boxes, (x, y, z), 4)
            && world.is_solid(x, y - 1, z)
            && !world.is_fluid(x, y, z)
            && !world.is_fluid(x, y + 1, z)
    };
    movement::find_path(world, start, dry, |_, _, _| 0, 800).filter(|p| !p.is_empty())
}

/// How far outside its boxes a job plugs the sources that run into it.
const UPSTREAM: i32 = 8;

/// Within so many blocks of the boxes, beside or over them.
fn near_boxes(boxes: &[Box3], c: (i32, i32, i32), r: i32) -> bool {
    boxes.iter().any(|b| {
        (b.x - r..=b.east + r).contains(&c.0)
            && (b.y - 1..=b.top + r).contains(&c.1)
            && (b.z - r..=b.south + r).contains(&c.2)
    })
}

/// The nearest source that feeds the running fluid of a section, looked for upstream (sideways and up) as far as 8
/// blocks outside the boxes. Only sources that run out are found, never the inside of a lake,
/// none on kept land or in the area of another job, and none at all where more than 40 run in (a sea, a river). Without it a pool two
/// blocks beside the job ran back in for good, and two bots plugged the floor of the pit over and over for 5 minutes.
fn source_upstream(
    world: &World,
    boxes: &[Box3],
    given_up: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    mut open: Vec<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let near = |c, r| near_boxes(boxes, c, r);
    let mut leaks = 0;
    // two of them out of reach for a minute each: enough, plug what runs in
    let missed = given_up
        .iter()
        .filter(|&&c| !near(c, 1) && world.is_fluid_source(c.0, c.1, c.2))
        .count();
    if open.is_empty() || missed >= 2 {
        return None;
    }
    let mut seen: HashSet<(i32, i32, i32)> = open.iter().copied().collect();
    let mut best: Option<(f64, (i32, i32, i32))> = None;
    while let Some((x, y, z)) = open.pop() {
        for c in [
            (x, y + 1, z),
            (x + 1, y, z),
            (x - 1, y, z),
            (x, y, z + 1),
            (x, y, z - 1),
        ] {
            if !world.is_fluid(c.0, c.1, c.2) || !near(c, UPSTREAM) || !seen.insert(c) {
                continue;
            }
            if !world.is_fluid_source(c.0, c.1, c.2) {
                if seen.len() < 4000 {
                    open.push(c);
                }
                continue;
            }
            leaks += 1;
            if leaks > 40 {
                return None;
            }
            if world.foreign.iter().any(|b| b.covers(c.0, c.1, c.2)) {
                continue;
            }
            if given_up.contains(&c)
                || world.is_protected(c.0, c.1, c.2)
                || world.find_place_support(c.0, c.1, c.2).is_none()
            {
                continue;
            }
            let d2 = (f64::from(c.0) + 0.5 - pose.xyz[0]).powi(2)
                + (f64::from(c.1) + 0.5 - pose.xyz[1]).powi(2)
                + (f64::from(c.2) + 0.5 - pose.xyz[2]).powi(2);
            if best.is_none_or(|b| d2 < b.0 || (d2 == b.0 && c < b.1)) {
                best = Some((d2, c));
            }
        }
    }
    best.map(|b| b.1)
}

fn pick_fill_fluid_cell(
    world: &World,
    boxes: &[Box3],
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let pz = pose.xyz[2];
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    let mut best_score = f64::MAX;
    let mut best = None;
    let mut best_in_reach = false;
    let mut stick_ok = false;

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if !world.is_fluid(x, y, z) {
                        continue;
                    }
                    let Some((sup, _)) = world.find_place_support(x, y, z) else {
                        continue;
                    };
                    if stick == Some((x, y, z)) {
                        stick_ok = true;
                    }
                    let in_reach =
                        dist_to_block(eye[0], eye[1], eye[2], sup.0, sup.1, sup.2) <= dig_reach();
                    let d2 = (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                    let src_bonus = if world.is_fluid_source(x, y, z) {
                        -20.0
                    } else {
                        0.0
                    };
                    let score = d2 + src_bonus + f64::from(y - b.y) * 4.0;
                    if score < best_score {
                        best_score = score;
                        best = Some((x, y, z));
                        best_in_reach = in_reach;
                    }
                }
            }
        }
    }
    // the best one changes as the bot moves: keep walking to the one chosen unless one can be placed now
    if stick_ok && !best_in_reach {
        return stick;
    }
    best
}

fn pick_mine_target(
    world: &World,
    boxes: &[Box3],
    names: &[String],
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let wanted: Vec<&str> = names
        .iter()
        .map(|s| s.strip_prefix("minecraft:").unwrap_or(s.as_str()))
        .collect();

    // The target being walked to stays the target: with the nearest one picked anew at every step, a step toward one
    // made another the nearest, whose way led back, and a bot went to and fro until the job's time ran out (mine_ore).
    let stick = stick.filter(|&(x, y, z)| {
        !skipped.contains(&(x, y, z))
            && !world.is_kept(x, y, z)
            && is_exposed(world, x, y, z)
            && boxes.iter().any(|b| {
                (b.x..=b.east).contains(&x)
                    && (b.y..=b.top).contains(&y)
                    && (b.z..=b.south).contains(&z)
            })
    });
    if let Some((x, y, z)) = stick {
        if world
            .block_name(x, y, z)
            .is_some_and(|n| wanted.contains(&n))
        {
            return stick;
        }
    }

    let mut best_direct_score = f64::MAX;
    let mut best_direct = None;
    let mut hidden_targets = Vec::new();

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) {
                        continue;
                    }
                    let Some(name) = world.block_name(x, y, z) else {
                        continue;
                    };
                    if wanted.contains(&name) && !world.is_kept(x, y, z) {
                        let d2 = (f64::from(x) + 0.5 - px).powi(2)
                            + (f64::from(y) + 0.5 - py).powi(2)
                            + (f64::from(z) + 0.5 - pz).powi(2);
                        if is_exposed(world, x, y, z)
                            || registry::find_block_by_name(name).is_some_and(|bi| bi.is_passable())
                        {
                            if d2 < best_direct_score {
                                best_direct_score = d2;
                                best_direct = Some((x, y, z));
                            }
                        } else {
                            hidden_targets.push((x, y, z));
                        }
                    }
                }
            }
        }
    }
    if best_direct.is_some() {
        return best_direct;
    }

    if let Some(&(ox, oy, oz)) = hidden_targets.first() {
        if let Some((x, y, z)) = stick {
            if world.is_solid(x, y, z)
                && !world.is_unbreakable(x, y, z)
                && !world.touches_fluid(x, y, z)
            {
                return stick;
            }
        }
        let mut best_blocker_score = f64::MAX;
        let mut best_blocker = None;
        for b in boxes {
            for y in b.y..=b.top {
                for z in b.z..=b.south {
                    for x in b.x..=b.east {
                        if skipped.contains(&(x, y, z)) || !world.is_solid(x, y, z) {
                            continue;
                        }
                        if world.is_unbreakable(x, y, z) || world.touches_fluid(x, y, z) {
                            continue;
                        }
                        if !is_exposed(world, x, y, z) {
                            continue;
                        }
                        let ore_d2 = (x - ox).pow(2) + (y - oy).pow(2) + (z - oz).pow(2);
                        let p_d2 =
                            (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                        let score = f64::from(ore_d2) * 4.0 + p_d2;
                        if score < best_blocker_score {
                            best_blocker_score = score;
                            best_blocker = Some((x, y, z));
                        }
                    }
                }
            }
        }
        return best_blocker;
    }
    None
}

/// The longest a bite is waited for: 32 server ticks, which a loaded server stretches (it ends as soon as the food
/// level rises).
const LEASE_EAT_TICKS: u64 = 240;

fn pick_tree_log_target(
    world: &World,
    boxes: &[Box3],
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let mut best_score = f64::MAX;
    let mut best = None;
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) {
                        continue;
                    }
                    let Some(name) = world.block_name(x, y, z) else {
                        continue;
                    };
                    if (!name.ends_with("_log") && !name.ends_with("_wood"))
                        || world.is_kept(x, y, z)
                    {
                        continue;
                    }
                    let d2 = (f64::from(x) + 0.5 - px).powi(2)
                        + (f64::from(y) + 0.5 - py).powi(2)
                        + (f64::from(z) + 0.5 - pz).powi(2);
                    // the log the bot is on its way to stays the target until one is in reach: two trees about
                    // as far off took turns with every step, and the bot walked between them for 14 minutes
                    let reach_bonus = if d2 <= 4.1 * 4.1 {
                        -2000.0
                    } else if stick == Some((x, y, z)) {
                        -1000.0
                    } else {
                        0.0
                    };
                    let score = d2 + reach_bonus + f64::from(y - b.y) * 3.0;
                    if score < best_score {
                        best_score = score;
                        best = Some((x, y, z));
                    }
                }
            }
        }
    }
    best
}

/// MANHATTAN_SHIELD=0: bots fight without (to compare).
fn use_shield() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("MANHATTAN_SHIELD").map_or(true, |v| v != "0"))
}

/// The cells to step back over from a group of mobs: up to three in a line on the level, to where the nearest of
/// them is farthest. None in a corner.
fn way_back(world: &World, pose: &Pose, mobs: &[TrackedEntity]) -> Option<Vec<(i32, i32, i32)>> {
    let f = pose.block_pos();
    let gap = |x: f64, z: f64| {
        mobs.iter()
            .map(|m| (m.xyz[0] - x).hypot(m.xyz[2] - z))
            .fold(f64::MAX, f64::min)
    };
    let mut best = (gap(pose.xyz[0], pose.xyz[2]) + 0.5, None);
    for (dx, dz) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ] {
        let mut way = Vec::new();
        for k in 1..=3 {
            let c = (f.0 + dx * k, f.1, f.2 + dz * k);
            let open = |x: i32, z: i32| {
                movement::is_open_for_body(world, x, f.1, z)
                    && movement::is_open_for_body(world, x, f.1 + 1, z)
            };
            if !world.is_solid(c.0, c.1 - 1, c.2)
                || !open(c.0, c.2)
                || !open(c.0 - dx, c.2)
                || !open(c.0, c.2 - dz)
            {
                break;
            }
            let (x, z) = (f64::from(c.0) + 0.5, f64::from(c.2) + 0.5);
            // not past a mob
            if gap(x, z) < 1.4 {
                break;
            }
            way.push(c);
            if gap(x, z) > best.0 {
                best = (gap(x, z), Some(way.clone()));
            }
        }
    }
    best.1
}

/// Whether a block the bot placed during a build has to go: solid, and not the block the plan has in that cell.
fn not_as_planned(world: &World, blocks: &[SchemCell], pos: (i32, i32, i32)) -> bool {
    if !world.is_solid(pos.0, pos.1, pos.2) {
        return false;
    }
    let got = world
        .get_block(pos.0, pos.1, pos.2)
        .map(|s| registry::block_info(s).name);
    blocks
        .iter()
        .find(|c| (c.x, c.y, c.z) == pos)
        .is_none_or(|c| got != Some(c.block.strip_prefix("minecraft:").unwrap_or(&c.block)))
}

fn pick_schem_fix_target(
    world: &World,
    blocks: &[SchemCell],
    pose: &Pose,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let mut best_score = f64::MAX;
    let mut best = None;
    for c in blocks {
        let Some(state) = world.get_block(c.x, c.y, c.z) else {
            continue;
        };
        let info = registry::block_info(state);
        if info.is_air() || info.is_fluid() || info.is_unbreakable() {
            continue;
        }
        let target_name = c.block.strip_prefix("minecraft:").unwrap_or(&c.block);
        if info.name == target_name {
            continue;
        }
        let d2 = (f64::from(c.x) + 0.5 - px).powi(2)
            + (f64::from(c.y) + 0.5 - py).powi(2)
            + (f64::from(c.z) + 0.5 - pz).powi(2);
        let score = f64::from(c.y) * 50.0 + d2;
        if score < best_score {
            best_score = score;
            best = Some((c.x, c.y, c.z));
        }
    }
    best
}

fn pick_schem_place_target<'a>(
    world: &World,
    blocks: &'a [SchemCell],
    inv: &Inventory,
    pose: &Pose,
    fix_mode: bool,
) -> Option<(&'a SchemCell, bool)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let feet = pose.block_pos();
    let mut best_sup_score = f64::MAX;
    let mut best_sup: Option<&SchemCell> = None;
    let mut best_unsup_score = f64::MAX;
    let mut best_unsup: Option<&SchemCell> = None;

    for c in blocks {
        let Some(state) = world.get_block(c.x, c.y, c.z) else {
            continue;
        };
        let info = registry::block_info(state);
        let target_name = c.block.strip_prefix("minecraft:").unwrap_or(&c.block);
        if info.name == target_name {
            continue;
        }
        if !info.is_air() && !info.is_passable() && !info.is_fluid() {
            if !fix_mode {
                continue;
            }
            continue;
        }
        if inv.find_exact_placeable_block(target_name).is_none() {
            continue;
        }
        let d2 = (f64::from(c.x) + 0.5 - px).powi(2)
            + (f64::from(c.y) + 0.5 - py).powi(2)
            + (f64::from(c.z) + 0.5 - pz).powi(2);
        let overlap_pen = if c.x == feet.0 && c.z == feet.2 && (c.y == feet.1 || c.y == feet.1 + 1)
        {
            8.0
        } else {
            0.0
        };
        let reach_bonus = if d2 <= 4.1 * 4.1 { -20.0 } else { 0.0 };
        let score = f64::from(c.y) * 100.0 + d2 + overlap_pen + reach_bonus;
        if world.find_place_support(c.x, c.y, c.z).is_some() {
            if score < best_sup_score {
                best_sup_score = score;
                best_sup = Some(c);
            }
        } else if score < best_unsup_score {
            best_unsup_score = score;
            best_unsup = Some(c);
        }
    }

    if let Some(c) = best_sup {
        Some((c, true))
    } else {
        best_unsup.map(|c| (c, false))
    }
}

fn pick_schem_scaffold_cell(
    world: &World,
    target: (i32, i32, i32),
    schem_set: &HashSet<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let candidates = [
        (target.0, target.1 - 1, target.2),
        (target.0 + 1, target.1, target.2),
        (target.0 - 1, target.1, target.2),
        (target.0, target.1, target.2 + 1),
        (target.0, target.1, target.2 - 1),
    ];
    for c in candidates {
        if !schem_set.contains(&c)
            && !world.is_solid(c.0, c.1, c.2)
            && world.find_place_support(c.0, c.1, c.2).is_some()
        {
            return Some(c);
        }
    }
    None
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

impl WorkerState {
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

/// Runs one connection. `joined_at` is set once the server let the bot into the game.
pub(crate) async fn run_bot_for(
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
    let (mut rx_half, tx_half) = io.socket.into_split();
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

#[cfg(test)]
mod tests {
    fn kicked(host: &str) -> WorkerState {
        let cfg = BotRunConfig {
            host: host.into(),
            port: 25565,
            identity: BotIdentity::Offline {
                username: "KickedBot".into(),
            },
            mode: Default::default(),
            tags: Vec::new(),
        };
        WorkerState::new("KickedBot", &cfg, None, mpsc::unbounded_channel().0)
    }

    #[test]
    fn a_bot_that_was_kicked_knows_its_own_blocks_again() {
        let mut before = kicked("one.example");
        before.world.own_placed.insert((8, 1, 2));
        drop(before);
        // on another server the same spot is not its block
        let mut elsewhere = kicked("two.example");
        elsewhere.take_back_own_blocks();
        assert!(elsewhere.world.own_placed.is_empty());
        let mut back = kicked("one.example");
        back.take_back_own_blocks();
        assert!(back.world.own_placed.contains(&(8, 1, 2)));
        // one that finished leaves nothing to know
        back.done = true;
        drop(back);
        let mut next = kicked("one.example");
        next.take_back_own_blocks();
        assert!(next.world.own_placed.is_empty());
    }

    #[test]
    fn counts_only_the_moves_the_server_has_not_answered() {
        let mut l = Lead::default();
        for i in 1..=9 {
            l.gone += 1.0;
            l.marked(i, i as u64);
        }
        assert!(l.blocks() > MAX_LEAD);
        l.answered(6);
        assert_eq!(l.blocks(), 3.0);
        l.answered(20);
        assert_eq!(l.blocks(), 0.0);
        assert!(l.oldest().is_none());
    }

    #[test]
    fn a_body_swims_among_water_plants() {
        for (name, wet) in [
            ("water", true),
            ("tall_seagrass", true),
            ("kelp_plant", true),
            ("sea_pickle", false),
            ("lava", false),
            ("short_grass", false),
        ] {
            let info = (0..40_000)
                .map(registry::block_info)
                .find(|b| b.name == name)
                .unwrap();
            assert_eq!(info.is_wet(), wet, "{name}");
        }
    }

    #[test]
    fn a_missing_shovel_is_fetched_when_that_is_quicker() {
        // a section of dirt by hand, 14 ticks a block more than with a shovel
        assert!(trip_pays(1500 * 14, 150.0));
        // a few blocks, or chests far away
        assert!(!trip_pays(60 * 14, 150.0));
        assert!(!trip_pays(1500 * 14, 2000.0));
    }

    #[test]
    fn a_sword_counts_for_cobwebs() {
        let web = crate::registry::find_block_by_name("cobweb")
            .unwrap()
            .start_id;
        let dirt = crate::registry::find_block_by_name("dirt")
            .unwrap()
            .start_id;
        let sword = crate::registry::find_item_by_name("iron_sword").unwrap().id;
        let ticks =
            |state, tool| crate::registry::break_ticks(state, tool, 0, None, None, true, false);
        assert!(ticks(web, None) >= 400 && ticks(web, Some(sword)) <= 10);
        assert_eq!(ticks(dirt, None), ticks(dirt, Some(sword)));
    }

    #[test]
    fn its_own_pillar_is_cleared_last() {
        let own: HashSet<_> = [(0, 60, 0)].into();
        let (pillar, left) = ((0, 60, 0, 1), (3, 68, 0, 1));
        assert_eq!(without_own(vec![pillar, left], &own), vec![left]);
        assert_eq!(without_own(vec![pillar], &own), vec![pillar]);
    }

    #[test]
    fn it_stays_with_a_bed_until_it_has_tried_it() {
        let (a, b, c) = ([0, 64, 0], [3, 64, 0], [9, 64, 0]);
        // a tried: b is next, and stays next when the walk there makes c the nearer one
        assert_eq!(next_bed(&[a, b, c], &[a], None), b);
        assert_eq!(next_bed(&[c, b, a], &[a], Some(b)), b);
        assert_eq!(next_bed(&[b, a, c], &[a, b], None), c);
        // the bed it was on its way to is gone
        assert_eq!(next_bed(&[a, c], &[a], Some(b)), c);
    }

    #[test]
    fn a_sections_drops_are_the_ones_in_it_and_right_beside_it() {
        let b = Box3::from_bounds([0, 60, 0, 15, 69, 15]);
        for at in [[8.5, 64.0, 8.5], [-1.5, 60.0, 8.0], [17.9, 57.1, 15.0]] {
            assert!(drop_belongs(&b, at), "{at:?}");
        }
        for at in [[-2.1, 60.0, 8.0], [8.0, 55.9, 8.0], [8.0, 60.0, 18.1]] {
            assert!(!drop_belongs(&b, at), "{at:?}");
        }
    }

    #[test]
    fn hurried_digs_stop_when_the_server_takes_them() {
        // (ticks passed + 1) * progress >= 0.7, and not a tick earlier
        for p in [0.95f32, 0.755, 0.7, 0.69, 0.35, 0.1778, 0.05, 0.004] {
            let t = hurried_ticks(p);
            assert!((t + 1) as f32 * p >= 0.6999, "{p}: {t}");
            assert!(t == 0 || (t as f32) * p < 0.7001, "{p}: {t}");
        }
        assert_eq!(hurried_ticks(0.755), 0);
        assert_eq!(hurried_ticks(0.1778), 3);
    }

    #[test]
    fn near_segment_sees_a_bot_in_the_line_of_fire() {
        assert!(!super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [0.3, 0.0, 1.0],
            1.3
        ));
        assert!(super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            1.3
        ));
        assert!(super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [5.0, 1.0, 0.0],
            1.3
        ));
        assert!(!super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [5.0, 2.0, 0.0],
            1.3
        ));
        assert!(!super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            1.3
        ));
        assert!(!super::near_segment(
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [12.0, 0.0, 0.0],
            1.3
        ));
    }

    #[test]
    fn bow_pitch_aims_a_little_up_far_away_and_steeply_up_at_the_rim() {
        let flat = super::bow_pitch(15.0, 0.0).unwrap();
        assert!(flat < 0.0 && flat > -6.0, "{flat}");
        let rim = super::bow_pitch(8.0, 8.0).unwrap();
        assert!(rim < -40.0 && rim > -80.0, "{rim}");
        let below = super::bow_pitch(6.0, -6.0).unwrap();
        assert!(below > 30.0, "{below}");
        assert!(super::bow_pitch(200.0, 30.0).is_none());
    }

    #[test]
    fn counts_the_blocks_a_bridge_takes() {
        let mut world = world_with_floor();
        world.set_block(2, -50, 5, 1);
        assert_eq!(blocks_to_cross(&world, (2, -49, 5), [20, -49, 5]), Some(18));
        assert_eq!(blocks_to_cross(&world, (2, -49, 5), [5, -49, 8]), Some(6));
        world.set_block(9, -50, 5, 1);
        assert_eq!(blocks_to_cross(&world, (2, -49, 5), [20, -49, 5]), Some(6));
        assert_eq!(blocks_to_cross(&world, (2, -49, 5), [2, -49, 60]), None);
        assert_eq!(blocks_to_cross(&world, (2, -60, 5), [20, -60, 5]), Some(0));
    }

    use super::*;
    use crate::world::{ChunkColumn, SectionStorage};

    fn world_with_floor() -> World {
        let mut world = World::default();
        for cx in 0..=1 {
            for cz in 0..=1 {
                let mut sections = vec![SectionStorage::Uniform(0); 24];
                let mut arr = Box::new([0u32; 4096]);
                for lz in 0..16 {
                    for lx in 0..16 {
                        arr[(3 << 8) | (lz << 4) | lx] = 1;
                    }
                }
                sections[0] = SectionStorage::Blocks(arr);
                world.chunks.insert(
                    (cx, cz),
                    ChunkColumn {
                        min_y: -64,
                        sections,
                    },
                );
            }
        }
        world
    }

    #[test]
    fn a_source_is_plugged_before_the_water_that_runs_from_it() {
        let mut world = world_with_floor();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        let floor = -61;
        let (source, flow) = ((6, floor + 1, 6), (1, floor + 1, 1));
        world.set_block(source.0, source.1, source.2, water);
        world.set_block(flow.0, flow.1, flow.2, water + 3);
        let b = Box3 {
            x: 0,
            y: floor + 1,
            z: 0,
            east: 7,
            top: floor + 4,
            south: 7,
        };
        let mut pose = Pose::default();
        pose.xyz = [0.5, f64::from(floor + 1), 0.5];
        let pick = |near| {
            super::pick_lease_plug_cell(&world, &[b], &HashSet::new(), &pose, None, near, true)
        };
        assert_eq!(pick(false), Some(source));
        assert_eq!(pick(true), Some(flow));
    }

    #[test]
    fn running_water_is_followed_to_its_source_outside_the_job() {
        let mut world = world_with_floor();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        let y = -60;
        // the job ends at x 5, the source lies at x 9 and runs in; another at x 12 runs nowhere near
        for x in 4..9 {
            world.set_block(x, y, 4, water + (9 - x) as u32);
        }
        world.set_block(9, y, 4, water);
        world.set_block(12, y, 12, water);
        let b = Box3 {
            x: 0,
            y,
            z: 0,
            east: 5,
            top: y + 3,
            south: 7,
        };
        let mut pose = Pose::default();
        pose.xyz = [4.5, f64::from(y), 3.5];
        let mut given_up = HashSet::new();
        let pick = |w: &World, g: &HashSet<_>, near| {
            super::pick_lease_plug_cell(w, &[b], g, &pose, None, near, true)
        };
        assert_eq!(pick(&world, &given_up, false), Some((9, y, 4)));
        assert!(
            pick(&world, &given_up, true).is_some_and(|c| c.0 <= 6),
            "at hand only: no walk to it"
        );
        // not on kept land, not in the area of another job
        let there = Box3 {
            x: 9,
            y,
            z: 4,
            east: 9,
            top: y,
            south: 4,
        };
        world.kept_boxes = vec![there];
        assert!(
            pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
            "protected"
        );
        world.kept_boxes.clear();
        world.foreign = vec![there];
        assert!(
            pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
            "another job"
        );
        world.foreign.clear();
        // the section has had its share of blocks out there
        let c = super::pick_lease_plug_cell(&world, &[b], &given_up, &pose, None, false, false);
        assert!(c.is_some_and(|c| c.0 <= 6), "no more upstream");
        given_up.insert((9, y, 4));
        assert!(
            pick(&world, &given_up, false).is_some_and(|c| c.0 <= 6),
            "out of reach: what runs in"
        );
    }

    #[test]
    fn gravel_that_came_down_on_the_bot_is_dug_first() {
        let mut world = world_with_floor();
        let id = |n: &str| crate::registry::find_block_by_name(n).unwrap().start_id;
        assert_eq!(super::buried_in(&world, [4.5, -60.0, 4.5]), None);
        world.set_block(4, -61, 4, id("gravel"));
        assert_eq!(super::buried_in(&world, [4.5, -60.0, 4.5]), None);
        world.set_block(4, -60, 4, id("gravel"));
        assert_eq!(
            super::buried_in(&world, [4.5, -60.0, 4.5]),
            Some((4, -60, 4))
        );
        world.set_block(4, -59, 4, id("sand"));
        assert_eq!(
            super::buried_in(&world, [4.5, -60.0, 4.5]),
            Some((4, -59, 4))
        );
        // (a stair or a path it stands in is no burial)
        world.set_block(5, -60, 4, id("stone"));
        assert_eq!(super::buried_in(&world, [5.5, -60.0, 4.5]), None);
    }

    #[test]
    fn the_water_it_stands_in_does_not_hold_the_bot() {
        let mut world = world_with_floor();
        let id = |n: &str| crate::registry::find_block_by_name(n).unwrap().start_id;
        let (me, side) = ((4, -60, 4), (5, -60, 4));
        world.set_block(4, -60, 4, id("water"));
        world.set_block(5, -60, 4, id("stone"));
        assert!(super::only_own_water(&world, me, side));
        // not the floor, not with other water behind it, never with lava
        assert!(!super::only_own_water(&world, me, (4, -61, 4)));
        world.set_block(6, -60, 4, id("water"));
        assert!(!super::only_own_water(&world, me, side));
        world.set_block(6, -60, 4, 0);
        world.set_block(4, -60, 4, id("lava"));
        assert!(!super::only_own_water(&world, me, side));
    }

    /// What a bot does on a one-block ledge high over the ground, on its way west with bridging off: the block it placed.
    async fn off_the_ledge(
        blocks: bool,
        change: impl FnOnce(&mut World),
    ) -> Option<(i32, i32, i32)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let _server = listener.accept().await.unwrap();
        let mut wire = super::WireWriter {
            compression: None,
            enc: None,
            tx: client.into_split().1,
        };
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id;
        let mut bot = super::WorkerState::new(
            "ledge",
            &super::BotRunConfig {
                host: "localhost".into(),
                port: 25565,
                identity: super::BotIdentity::Offline {
                    username: "ledge".into(),
                },
                mode: Default::default(),
                tags: Vec::new(),
            },
            None,
            tokio::sync::mpsc::unbounded_channel().0,
        );
        bot.world = world_with_floor();
        bot.world.set_block(4, -21, 4, stone);
        bot.world.set_block(4, -18, 4, stone);
        change(&mut bot.world);
        bot.pose.xyz = [4.5, -20.0, 4.5];
        bot.stepper.on_ground = true;
        bot.health = 20.0;
        if blocks {
            let item_id = crate::registry::find_item_by_name("cobblestone")
                .unwrap()
                .id;
            bot.inv.slots[36] = Some(crate::inventory::SlotItem {
                item_id,
                count: 8,
                efficiency: 0,
            });
        }
        bot.unstick_toward(&mut wire, [1, -20, 4], false, false)
            .await
            .unwrap();
        assert!(bot.pending_places.len() <= 1);
        bot.pending_places.first().map(|p| p.target)
    }

    #[tokio::test]
    async fn a_ledge_gets_a_floor_block_only_with_no_other_way_off() {
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id;
        let floor = (3, -21, 4);
        assert_eq!(off_the_ledge(true, |_| {}).await, Some(floor));
        // a floor two under the step, a drop it survives, ground close under its own block: no block
        assert_eq!(
            off_the_ledge(true, |w| {
                w.set_block(3, -23, 4, stone);
            })
            .await,
            None
        );
        assert_eq!(
            off_the_ledge(true, |w| {
                w.set_block(3, -30, 4, stone);
            })
            .await,
            None
        );
        assert_eq!(
            off_the_ledge(true, |w| {
                w.set_block(4, -23, 4, stone);
            })
            .await,
            None
        );
        // never on protected or locked land, and none without blocks
        let kept = Box3 {
            x: 3,
            y: -64,
            z: 4,
            east: 3,
            top: 300,
            south: 4,
        };
        assert_eq!(
            off_the_ledge(true, |w| w.kept_boxes = vec![kept]).await,
            None
        );
        assert_eq!(off_the_ledge(false, |_| {}).await, None);
    }

    #[test]
    fn a_step_up_behind_a_block_is_shut() {
        let mut world = world_with_floor();
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id;
        let (here, feet) = ((4, -60, 4), (5, -60, 4));
        assert_eq!(super::step_up_shut(&world, here, feet), None);
        world.set_block(5, -60, 4, stone);
        assert_eq!(super::step_up_shut(&world, here, feet), None);
        world.set_block(5, -59, 4, stone);
        assert_eq!(super::step_up_shut(&world, here, feet), Some((5, -59, 4)));
    }

    #[test]
    fn drops_beyond_a_wall_are_no_walk_away() {
        let mut world = world_with_floor();
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id;
        let y = -60;
        let cells: HashSet<_> = [(12, y, 4), (13, y, 5)].into_iter().collect();
        assert!(super::way_to_any(&world, (4, y, 4), &cells));
        for a in 1..=7 {
            for h in 0..3 {
                for (x, z) in [(1, a), (7, a), (a, 1), (a, 7)] {
                    world.set_block(x, y + h, z, stone);
                }
            }
        }
        assert!(!super::way_to_any(&world, (4, y, 4), &cells));
    }

    #[test]
    fn the_way_out_of_a_pool_ends_on_dry_ground() {
        let mut world = world_with_floor();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        let y = -60;
        for x in 6..10 {
            for z in 0..8 {
                world.set_block(x, y, z, water);
            }
        }
        let b = Box3 {
            x: 0,
            y,
            z: 0,
            east: 4,
            top: y + 3,
            south: 7,
        };
        let way = super::shore_path(&world, &[b], (8, y, 4)).unwrap();
        let &(x, _, z) = way.last().unwrap();
        assert!(
            !world.is_fluid(x, y, z) && world.is_solid(x, y - 1, z),
            "{way:?}"
        );
    }

    #[test]
    fn a_sea_beside_the_job_is_not_dammed() {
        let mut world = world_with_floor();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        let y = -60;
        // a shore 14 long and 4 deep that runs in over 3 blocks
        for z in 0..14 {
            for h in 0..4 {
                for x in 5..9 {
                    world.set_block(x, y + h, z, water + (9 - x) as u32);
                }
                for x in 9..14 {
                    world.set_block(x, y + h, z, water);
                }
            }
        }
        let b = Box3 {
            x: 0,
            y,
            z: 0,
            east: 5,
            top: y + 3,
            south: 13,
        };
        let mut pose = Pose::default();
        pose.xyz = [4.5, f64::from(y), 3.5];
        let c =
            super::pick_lease_plug_cell(&world, &[b], &HashSet::new(), &pose, None, false, true);
        assert!(c.is_some_and(|c| c.0 <= 6), "{c:?}");
    }

    #[test]
    fn plugging_outside_the_job_digs_only_in_the_job() {
        let mut world = world_with_floor();
        let b = Box3 {
            x: 0,
            y: -61,
            z: 0,
            east: 5,
            top: -58,
            south: 7,
        };
        assert!(!world.is_kept(7, -61, 4));
        world.plug_only = Some(vec![b]);
        assert!(world.is_kept(7, -61, 4) && !world.is_kept(5, -61, 4));
    }

    #[test]
    fn the_areas_of_other_jobs_are_known() {
        let at = |x: i32| Box3 {
            x,
            y: 0,
            z: 900_000,
            east: x + 9,
            top: 9,
            south: 900_009,
        };
        super::job_areas()
            .lock()
            .unwrap()
            .insert("own".into(), vec![vec![at(0), at(10)], vec![at(40)]]);
        super::job_areas()
            .lock()
            .unwrap()
            .insert("other".into(), vec![vec![at(60)]]);
        let mut x: Vec<i32> = super::other_areas(&[at(0)])
            .iter()
            .filter(|b| b.z == 900_000)
            .map(|b| b.x)
            .collect();
        x.sort_unstable();
        assert_eq!(x, [40, 60]);
    }

    #[test]
    fn skips_fluid_adjacent_in_unsealed_mode_and_finds_plug_in_seal_mode() {
        let mut world = world_with_floor();
        let stone = registry::find_block_by_name("stone").unwrap().start_id;
        let water = registry::find_block_by_name("water").unwrap().start_id;
        for x in 4..=6 {
            world.set_block(x, -60, 4, stone);
        }
        world.set_block(7, -60, 4, water);
        let boxes = vec![Box3 {
            x: 4,
            y: -60,
            z: 4,
            east: 6,
            top: -60,
            south: 4,
        }];
        let pose = Pose {
            xyz: [3.5, -60.0, 4.5],
            angles: [0.0, 0.0],
        };
        let skipped = HashSet::new();
        let t1 = pick_clear_target(
            &world,
            &boxes,
            &[],
            None,
            &skipped,
            &pose,
            false,
            None,
            &|_| true,
            true,
        );
        assert_ne!(t1, Some((6, -60, 4)));

        world.set_block(4, -60, 4, 0);
        world.set_block(5, -60, 4, 0);
        assert_eq!(
            pick_clear_target(
                &world,
                &boxes,
                &[],
                None,
                &skipped,
                &pose,
                false,
                None,
                &|_| true,
                true
            ),
            None
        );
        assert_eq!(
            pick_seal_plug_cell(&world, &boxes, &[], &HashSet::new(), &pose),
            Some((7, -60, 4))
        );
    }

    #[test]
    fn a_log_on_the_way_stays_the_target_until_one_is_in_reach() {
        let mut world = world_with_floor();
        let log = registry::find_block_by_name("spruce_log").unwrap().start_id;
        world.set_block(0, -60, 5, log);
        world.set_block(12, -60, 5, log);
        let boxes = vec![Box3 {
            x: 0,
            y: -60,
            z: 0,
            east: 15,
            top: -55,
            south: 10,
        }];
        let at = |x: f64| Pose {
            xyz: [x, -60.0, 5.5],
            angles: [0.0, 0.0],
        };
        let pick =
            |x: f64, stick| pick_tree_log_target(&world, &boxes, &HashSet::new(), &at(x), stick);
        assert_eq!(pick(6.0, None), Some((0, -60, 5)));
        assert_eq!(pick(6.0, Some((12, -60, 5))), Some((12, -60, 5)));
        assert_eq!(pick(2.0, Some((12, -60, 5))), Some((0, -60, 5)));
    }

    #[test]
    fn fill_water_prioritizes_supported_sources() {
        let mut world = world_with_floor();
        let water = registry::find_block_by_name("water").unwrap().start_id;
        world.set_block(5, -60, 5, water);
        world.set_block(6, -60, 5, water + 1);
        let boxes = vec![Box3 {
            x: 5,
            y: -60,
            z: 5,
            east: 6,
            top: -60,
            south: 5,
        }];
        let pose = Pose {
            xyz: [6.5, -60.0, 5.5],
            angles: [0.0, 0.0],
        };
        assert_eq!(
            pick_fill_fluid_cell(&world, &boxes, &pose, None),
            Some((5, -60, 5))
        );
    }

    #[test]
    fn pillar_target_tracks_air_above_floor_during_jump() {
        let mut world = world_with_floor();
        let mut pose = Pose {
            xyz: [5.5, -60.0, 5.5],
            angles: [0.0, 0.0],
        };
        assert_eq!(
            pillar_target_cell(&world, pose.block_pos().1, 5, 5),
            (5, -60, 5)
        );

        let mut stepper = Stepper::default();
        stepper.on_ground = true;
        stepper.trigger_jump();
        let mut placed_at = None;
        for _ in 0..8 {
            stepper.tick(&mut pose, &world);
            let cell = pillar_target_cell(&world, pose.block_pos().1, 5, 5);
            assert_eq!(cell, (5, -60, 5));
            if pose.xyz[1] >= f64::from(cell.1 + 1) + 0.02 {
                placed_at = Some(cell);
                world.set_block(cell.0, cell.1, cell.2, 1);
                break;
            }
        }
        assert_eq!(placed_at, Some((5, -60, 5)));
    }

    #[test]
    fn schem_place_picks_bottom_supported_cell_first() {
        let mut world = world_with_floor();
        let mut inv = Inventory::default();
        let stone_item = registry::find_item_by_name("stone").unwrap().id;
        inv.slots[36] = Some(crate::inventory::SlotItem {
            item_id: stone_item,
            count: 64,
            efficiency: 0,
        });
        let blocks = vec![
            SchemCell {
                x: 5,
                y: -59,
                z: 5,
                block: "stone".into(),
            },
            SchemCell {
                x: 5,
                y: -60,
                z: 5,
                block: "stone".into(),
            },
        ];
        let pose = Pose {
            xyz: [3.5, -60.0, 5.5],
            angles: [0.0, 0.0],
        };
        let (cell, has_sup) = pick_schem_place_target(&world, &blocks, &inv, &pose, true).unwrap();
        assert!(has_sup);
        assert_eq!((cell.x, cell.y, cell.z), (5, -60, 5));

        let stone_block = registry::find_block_by_name("stone").unwrap().start_id;
        world.set_block(5, -60, 5, stone_block);
        let (cell2, has_sup2) =
            pick_schem_place_target(&world, &blocks, &inv, &pose, true).unwrap();
        assert!(has_sup2);
        assert_eq!((cell2.x, cell2.y, cell2.z), (5, -59, 5));
    }

    #[test]
    fn a_chest_is_dug_only_in_the_sections_boxes() {
        let mut world = world_with_floor();
        for (x, name) in [(5, "chest"), (6, "barrel"), (7, "stone")] {
            world.set_block(
                x,
                -60,
                5,
                registry::find_block_by_name(name).unwrap().start_id,
            );
        }
        assert!(!world.is_unbreakable(5, -60, 5));
        world.work_boxes = Some(vec![Box3::new(20, -60, 20, 30, -60, 30).unwrap()]);
        assert!(
            world.is_unbreakable(5, -60, 5)
                && world.is_unbreakable(6, -60, 5)
                && !world.is_unbreakable(7, -60, 5)
        );
        world.work_boxes = Some(vec![Box3::new(4, -60, 4, 5, -60, 6).unwrap()]);
        assert!(!world.is_unbreakable(5, -60, 5) && world.is_unbreakable(6, -60, 5));
    }

    #[test]
    fn no_block_goes_where_it_keeps_a_container_shut() {
        let mut world = world_with_floor();
        for (x, name) in [(5, "chest"), (9, "shulker_box"), (13, "barrel")] {
            world.set_block(
                x,
                -60,
                5,
                registry::find_block_by_name(name).unwrap().start_id,
            );
        }
        assert!(!world.would_shut_container(5, -59, 5));
        world.work_boxes = Some(vec![Box3::new(20, -60, 20, 30, -60, 30).unwrap()]);
        assert!(world.would_shut_container(5, -59, 5) && !world.would_shut_container(6, -60, 5));
        assert!(world.would_shut_container(9, -59, 5) && world.would_shut_container(10, -60, 5));
        assert!(!world.would_shut_container(13, -59, 5));
        world.work_boxes = Some(vec![Box3::new(4, -60, 4, 6, -58, 6).unwrap()]);
        assert!(!world.would_shut_container(5, -59, 5));
    }

    #[test]
    fn many_bots_spread_out_at_a_chest() {
        let mut world = world_with_floor();
        let chest = (10, -60, 10);
        world.set_block(
            10,
            -60,
            10,
            registry::find_block_by_name("chest").unwrap().start_id,
        );
        let end = (10, -60, 7);
        let mut at: HashMap<(i32, i32, i32), usize> = HashMap::new();
        for bot in 0..64 {
            let mut c = end;
            for next in way_to_own_place(&world, end, chest, bot) {
                assert_eq!((next.0 - c.0).abs() + (next.2 - c.2).abs(), 1);
                assert!(is_standable(&world, next.0, next.1, next.2));
                c = next;
            }
            *at.entry(c).or_default() += 1;
        }
        assert!(at.values().all(|n| *n <= 3), "{at:?}");
        assert!(way_to_own_place(&world, (20, -60, 20), chest, 5).is_empty());
    }

    #[test]
    fn a_wrong_block_of_a_build_goes_and_a_right_one_stays() {
        let mut world = world_with_floor();
        let id = |n: &str| registry::find_block_by_name(n).unwrap().start_id;
        let blocks = vec![
            SchemCell {
                x: 5,
                y: -60,
                z: 5,
                block: "minecraft:oak_log".into(),
            },
            SchemCell {
                x: 6,
                y: -60,
                z: 5,
                block: "stone".into(),
            },
        ];
        assert!(!not_as_planned(&world, &blocks, (5, -60, 5)));
        world.set_block(5, -60, 5, id("stone"));
        world.set_block(6, -60, 5, id("stone"));
        world.set_block(7, -60, 5, id("stone"));
        assert!(not_as_planned(&world, &blocks, (5, -60, 5)));
        assert!(!not_as_planned(&world, &blocks, (6, -60, 5)));
        assert!(not_as_planned(&world, &blocks, (7, -60, 5)));
    }
}
