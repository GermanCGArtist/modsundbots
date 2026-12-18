//! Minecraft 26.3 (protocol 777) Play packet IDs, encoders, and teleport pose state.

use crate::wire::{num, pack_block_pos, var, var_i32};
use anyhow::{Result, ensure};

pub const PROTOCOL: usize = 777;

// Clientbound Play packet IDs (26.3 GameProtocols)
pub const CB_ADD_ENTITY: usize = 1;
#[allow(dead_code)]
pub const CB_BLOCK_CHANGED_ACK: usize = 4;
pub const CB_BLOCK_UPDATE: usize = 8;
pub const CB_CHUNK_BATCH_FINISHED: usize = 11;
pub const CB_CUSTOM_PAYLOAD: usize = 24;
pub const CB_DISCONNECT: usize = 32;
pub const CB_ENTITY_POSITION_SYNC: usize = 35;
pub const CB_FORGET_LEVEL_CHUNK: usize = 38;
pub const CB_KEEP_ALIVE: usize = 45;
pub const CB_LEVEL_CHUNK_WITH_LIGHT: usize = 46;
pub const CB_LOGIN: usize = 50;
pub const CB_MOVE_ENTITY_POS: usize = 54;
pub const CB_MOVE_ENTITY_POS_ROT: usize = 55;
pub const CB_PING: usize = 62;
pub const CB_PLAYER_POSITION: usize = 73;
pub const CB_REMOVE_ENTITIES: usize = 78;
pub const CB_RESPAWN: usize = 84;
pub const CB_SECTION_BLOCKS_UPDATE: usize = 86;
pub const CB_SET_ENTITY_DATA: usize = 101;
pub const CB_SET_HEALTH: usize = 106;
pub const CB_SET_HELD_SLOT: usize = 107;
pub const CB_TAKE_ITEM_ENTITY: usize = 127;
pub const CB_TELEPORT_ENTITY: usize = 128;

// Serverbound Play packet IDs (26.3 GameProtocols)
pub const SB_ACCEPT_TELEPORTATION: usize = 0;
pub const SB_ATTACK: usize = 1;
pub const SB_CHUNK_BATCH_RECEIVED: usize = 11;
pub const SB_CLIENT_COMMAND: usize = 12;
pub const SB_CLIENT_TICK_END: usize = 13;
pub const SB_CUSTOM_PAYLOAD: usize = 22;
pub const SB_KEEP_ALIVE: usize = 28;
#[allow(dead_code)]
pub const SB_MOVE_PLAYER_POS: usize = 30;
pub const SB_MOVE_PLAYER_POS_ROT: usize = 31;
#[allow(dead_code)]
pub const SB_MOVE_PLAYER_ROT: usize = 32;
#[allow(dead_code)]
pub const SB_MOVE_PLAYER_STATUS_ONLY: usize = 33;
pub const SB_PLAYER_ACTION: usize = 41;
pub const SB_PLAYER_LOADED: usize = 44;
pub const SB_PONG: usize = 45;
pub const SB_PUNCH: usize = 46;
pub const SB_SET_CARRIED_ITEM: usize = 54;
#[allow(dead_code)]
pub const SB_USE_ITEM: usize = 67;

#[allow(dead_code)]
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerActionKind {
    StartDestroyBlock = 0,
    ChangeDestroyDirection = 1,
    AbortDestroyBlock = 2,
    StopDestroyBlock = 3,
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

pub fn encode_attack(entity_id: i32) -> Vec<u8> {
    var(entity_id as u32 as usize)
}

#[allow(dead_code)]
pub fn encode_use_item(hand: usize, sequence: i32, yaw: f32, pitch: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend(var(hand));
    out.extend(var_i32(sequence));
    out.extend(yaw.to_be_bytes());
    out.extend(pitch.to_be_bytes());
    out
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
