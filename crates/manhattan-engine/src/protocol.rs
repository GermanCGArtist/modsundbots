//! Minecraft 26.3 (protocol 777) Play packet IDs, encoders, and teleport pose state.

use crate::fleet::{CHANNEL, frame_for_wire};
use crate::wire::{Wire, num, pack_block_pos, string, var, var_i32};
use anyhow::{Result, ensure};

pub const PROTOCOL: usize = 777;

// Clientbound Play packet IDs (26.3 GameProtocols)
#[allow(dead_code)]
pub const CB_BLOCK_CHANGED_ACK: usize = 4;
pub const CB_BLOCK_UPDATE: usize = 8;
pub const CB_CHUNK_BATCH_FINISHED: usize = 11;
pub const CB_ADD_ENTITY: usize = 1;
pub const CB_CONTAINER_CLOSE: usize = 17;
pub const CB_CONTAINER_SET_CONTENT: usize = 18;
pub const CB_CONTAINER_SET_SLOT: usize = 20;
pub const CB_CUSTOM_PAYLOAD: usize = 24;
pub const CB_DAMAGE_EVENT: usize = 25;
pub const CB_DISCONNECT: usize = 32;
pub const CB_ENTITY_POSITION_SYNC: usize = 35;
pub const CB_EXPLODE: usize = 36;
pub const CB_FORGET_LEVEL_CHUNK: usize = 38;
pub const CB_KEEP_ALIVE: usize = 45;
pub const CB_LEVEL_CHUNK_WITH_LIGHT: usize = 46;
pub const CB_LOGIN: usize = 50;
pub const CB_MOVE_ENTITY_POS: usize = 54;
pub const CB_MOVE_ENTITY_POS_ROT: usize = 55;
pub const CB_OPEN_SCREEN: usize = 60;
pub const CB_PING: usize = 62;
pub const CB_PLAYER_POSITION: usize = 73;
pub const CB_REMOVE_ENTITIES: usize = 78;
pub const CB_REMOVE_MOB_EFFECT: usize = 79;
pub const CB_RESPAWN: usize = 84;
pub const CB_SECTION_BLOCKS_UPDATE: usize = 86;
pub const CB_SET_ENTITY_DATA: usize = 101;
pub const CB_SET_HEALTH: usize = 106;
pub const CB_SET_HELD_SLOT: usize = 107;
pub const CB_SET_PASSENGERS: usize = 109;
pub const CB_SET_PLAYER_INVENTORY: usize = 110;
pub const CB_SET_TIME: usize = 115;
pub const CB_TAKE_ITEM_ENTITY: usize = 127;
pub const CB_TELEPORT_ENTITY: usize = 128;
pub const CB_UPDATE_MOB_EFFECT: usize = 135;

pub const MOB_EFFECT_HASTE: usize = 2;
pub const MOB_EFFECT_MINING_FATIGUE: usize = 3;

// Serverbound Play packet IDs (26.3 GameProtocols)
pub const SB_ACCEPT_TELEPORTATION: usize = 0;
pub const SB_ATTACK: usize = 1;
pub const SB_CHUNK_BATCH_RECEIVED: usize = 11;
pub const SB_CLIENT_COMMAND: usize = 12;
pub const SB_CLIENT_TICK_END: usize = 13;
pub const SB_CONTAINER_CLICK: usize = 18;
pub const SB_CONTAINER_CLOSE: usize = 19;
pub const SB_CUSTOM_PAYLOAD: usize = 22;
pub const SB_KEEP_ALIVE: usize = 28;
pub const SB_MOVE_PLAYER_POS: usize = 30;
pub const SB_MOVE_PLAYER_POS_ROT: usize = 31;
pub const SB_MOVE_PLAYER_ROT: usize = 32;
pub const SB_MOVE_PLAYER_STATUS_ONLY: usize = 33;
pub const SB_PLAYER_ACTION: usize = 41;
pub const SB_PLAYER_COMMAND: usize = 42;
pub const SB_PLAYER_INPUT: usize = 43;
pub const SB_PLAYER_LOADED: usize = 44;
pub const SB_PONG: usize = 45;
pub const SB_PUNCH: usize = 46;
pub const SB_SET_CARRIED_ITEM: usize = 54;
pub const SB_USE_ITEM_ON: usize = 66;
pub const SB_USE_ITEM: usize = 67;

#[allow(dead_code)]
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerActionKind {
    StartDestroyBlock = 0,
    ChangeDestroyDirection = 1,
    AbortDestroyBlock = 2,
    StopDestroyBlock = 3,
    // (26.3: 4 drops the stack in hand, 5 one of it)
    ReleaseUseItem = 6,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Down = 0,
    Up = 1,
    North = 2,
    South = 3,
    West = 4,
    East = 5,
}

// Protocol 777 acknowledges the resolved position and rotation as well as the id.
#[derive(Default, Debug, Clone)]
pub struct Pose {
    pub xyz: [f64; 3],
    pub angles: [f32; 2],
}

impl Pose {
    pub fn teleport(&mut self, mut data: &[u8]) -> Result<Vec<u8>> {
        let mut reply = var(num(&mut data)?);
        ensure!(
            data.len() == 60,
            "unexpected teleport length {}",
            data.len()
        );
        let flags = u32::from_be_bytes(data[56..].try_into()?);
        for (i, dst) in self.xyz.iter_mut().enumerate() {
            let value = f64::from_be_bytes(data[i * 8..i * 8 + 8].try_into()?);
            *dst = if flags & (1 << i) != 0 {
                *dst + value
            } else {
                value
            };
            reply.extend(dst.to_be_bytes());
        }
        // Bytes 24..48 are velocity, which is not part of the acknowledgement.
        for (i, dst) in self.angles.iter_mut().enumerate() {
            let value = f32::from_be_bytes(data[48 + i * 4..52 + i * 4].try_into()?);
            *dst = if flags & (8 << i) != 0 {
                *dst + value
            } else {
                value
            };
            reply.extend(dst.to_be_bytes());
        }
        Ok(reply)
    }

    pub fn block_pos(&self) -> (i32, i32, i32) {
        (
            self.xyz[0].floor() as i32,
            self.xyz[1].floor() as i32,
            self.xyz[2].floor() as i32,
        )
    }
}

pub fn encode_move_pos_rot(pose: &Pose, on_ground: bool, horizontal_collision: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.extend(pose.xyz[0].to_be_bytes());
    out.extend(pose.xyz[1].to_be_bytes());
    out.extend(pose.xyz[2].to_be_bytes());
    out.extend(pose.angles[0].to_be_bytes());
    out.extend(pose.angles[1].to_be_bytes());
    let flags = u8::from(on_ground) | (u8::from(horizontal_collision) << 1);
    out.push(flags);
    out
}

fn move_flags(on_ground: bool, horizontal_collision: bool) -> u8 {
    u8::from(on_ground) | (u8::from(horizontal_collision) << 1)
}

pub fn encode_move_pos(pose: &Pose, on_ground: bool, horizontal_collision: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(25);
    out.extend(pose.xyz[0].to_be_bytes());
    out.extend(pose.xyz[1].to_be_bytes());
    out.extend(pose.xyz[2].to_be_bytes());
    out.push(move_flags(on_ground, horizontal_collision));
    out
}

pub fn encode_move_rot(pose: &Pose, on_ground: bool, horizontal_collision: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.extend(pose.angles[0].to_be_bytes());
    out.extend(pose.angles[1].to_be_bytes());
    out.push(move_flags(on_ground, horizontal_collision));
    out
}

pub fn encode_move_status(on_ground: bool, horizontal_collision: bool) -> Vec<u8> {
    vec![move_flags(on_ground, horizontal_collision)]
}

pub fn encode_player_action(
    action: PlayerActionKind,
    x: i32,
    y: i32,
    z: i32,
    face: Direction,
    sequence: i32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(action as usize));
    out.extend(pack_block_pos(x, y, z).to_be_bytes());
    out.push(face as u8);
    out.extend(var_i32(sequence));
    out
}

pub fn encode_set_carried_item(slot: i16) -> Vec<u8> {
    slot.to_be_bytes().to_vec()
}

/// Encodes `ServerboundUseItemOnPacket` for Minecraft 26.3.
#[allow(clippy::too_many_arguments)]
pub fn encode_use_item_on(
    hand: usize,
    x: i32,
    y: i32,
    z: i32,
    face: Direction,
    cursor: [f32; 3],
    inside: bool,
    world_border_hit: bool,
    sequence: i32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend(var(hand));
    out.extend(pack_block_pos(x, y, z).to_be_bytes());
    out.extend(var(face as usize));
    out.extend(cursor[0].to_be_bytes());
    out.extend(cursor[1].to_be_bytes());
    out.extend(cursor[2].to_be_bytes());
    out.push(u8::from(inside));
    out.push(u8::from(world_border_hit));
    out.extend(var_i32(sequence));
    out
}

/// Encodes `ServerboundUseItemPacket` for Minecraft 26.3 (`hand`, `sequence`, `yRot`, `xRot`).
pub fn encode_use_item(hand: usize, sequence: i32, yaw: f32, pitch: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(hand));
    out.extend(var_i32(sequence));
    out.extend(yaw.to_be_bytes());
    out.extend(pitch.to_be_bytes());
    out
}

/// Swaps `inv_slot` (player container slot `9..=35`) with `hotbar_slot` (`0..=8`).
pub fn encode_swap_to_hotbar(state_id: i32, inv_slot: i16, hotbar_slot: i8) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(0)); // player containerId = 0
    out.extend(var_i32(state_id));
    out.extend(inv_slot.to_be_bytes());
    out.push(hotbar_slot as u8);
    out.extend(var(2)); // ContainerInput::SWAP = 2
    out.extend(var(0)); // changedSlots map len = 0
    out.push(0); // carriedItem HashedStack empty
    out
}

/// Asks for the player's whole inventory: the server sends it after a click with an old state number, and this click
/// (outside the window, with nothing on the cursor) does nothing else.
pub fn encode_resync(state_id: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(0)); // player containerId = 0
    out.extend(var_i32((state_id + 1000) & 0x7fff));
    out.extend((-999i16).to_be_bytes());
    out.push(0); // left button
    out.extend(var(0)); // ContainerInput::PICKUP = 0
    out.extend(var(0)); // changedSlots map len = 0
    out.push(0); // carriedItem empty
    out
}

pub fn encode_container_quick_move(container_id: i32, state_id: i32, slot: i16) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(container_id as u32 as usize));
    out.extend(var_i32(state_id));
    out.extend(slot.to_be_bytes());
    out.push(0); // button = 0 (left click)
    out.extend(var(1)); // ContainerInput::QUICK_MOVE = 1
    out.extend(var(0)); // changedSlots len = 0
    out.push(0); // carriedItem empty
    out
}

/// Exchange a container's slot with a hotbar slot (0..9).
pub fn encode_container_swap(container_id: i32, state_id: i32, slot: i16, hotbar: i8) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(container_id as u32 as usize));
    out.extend(var_i32(state_id));
    out.extend(slot.to_be_bytes());
    out.push(hotbar as u8);
    out.extend(var(2)); // ContainerInput::SWAP = 2
    out.extend(var(0)); // changedSlots len = 0
    out.push(0); // carriedItem empty
    out
}

pub fn encode_container_close(container_id: i32) -> Vec<u8> {
    var(container_id as u32 as usize)
}

pub fn encode_attack(entity_id: i32) -> Vec<u8> {
    var(entity_id as u32 as usize)
}

/// `ServerboundPlayerCommandPacket`: entity id, action (26.3 `Action`: 1 START_SPRINTING, 2 STOP_SPRINTING), data.
pub fn encode_player_command(entity_id: i32, action: i32) -> Vec<u8> {
    [
        crate::wire::var(entity_id as u32 as usize),
        crate::wire::var(action as usize),
        crate::wire::var(0),
    ]
    .concat()
}

/// Encodes `ServerboundPlayerInputPacket` bitflags verified from MC 26.3 `Input$1`.
pub fn encode_player_input(
    forward: bool,
    backward: bool,
    left: bool,
    right: bool,
    jump: bool,
    shift: bool,
    sprint: bool,
) -> Vec<u8> {
    let flags = u8::from(forward)
        | (u8::from(backward) << 1)
        | (u8::from(left) << 2)
        | (u8::from(right) << 3)
        | (u8::from(jump) << 4)
        | (u8::from(shift) << 5)
        | (u8::from(sprint) << 6);
    vec![flags]
}

pub async fn send_fleet_json(io: &mut Wire, envelope: &serde_json::Value) -> Result<()> {
    let raw = envelope.to_string();
    for frame in frame_for_wire(&raw)? {
        io.send(
            SB_CUSTOM_PAYLOAD,
            &[string(CHANNEL), string(&frame)].concat(),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledge_relative_teleport() {
        let mut pose = Pose::default();
        let mut frame = vec![0; 61];
        frame[0] = 42;
        frame[1..9].copy_from_slice(&12.5f64.to_be_bytes());
        frame[49..53].copy_from_slice(&30f32.to_be_bytes());
        let reply = pose.teleport(&frame).unwrap();
        assert_eq!(reply.len(), 33);
        assert_eq!(&reply[25..29], &30f32.to_be_bytes());
        frame[60] = 9;
        let reply = pose.teleport(&frame).unwrap();
        assert_eq!(&reply[1..9], &25f64.to_be_bytes());
        assert_eq!(&reply[25..29], &60f32.to_be_bytes());
        assert!(pose.teleport(&frame[..60]).is_err());
    }
}
