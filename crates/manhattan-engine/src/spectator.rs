use super::WorkerState;
use crate::world::SectionStorage;
use std::collections::HashSet;
use viewer_protocol::{Block, Column, Frame, Subscriber};

pub(super) struct Spectator {
    link: std::sync::Mutex<Subscriber>,
    known: HashSet<Column>,
    pending: HashSet<Block>,
    seq: u64,
}
impl Spectator {
    pub(super) fn new(name: &str) -> Self {
        Self {
            link: Subscriber::register(name).into(),
            known: Default::default(),
            pending: Default::default(),
            seq: 0,
        }
    }
}
impl WorkerState {
    pub(super) fn view_tick(&mut self) {
        let v = &mut self.viewer;
        let (reset, demand) = v.link.get_mut().unwrap().poll();
        if reset {
            v.known.clear();
            v.pending.clear();
            v.seq = 0;
            self.world.view_dirty = None;
        }
        let Some((req, reply)) = demand else { return };
        // A zero radius releases all subscriptions until the next request.
        if req.radius == 0 {
            self.world.view_dirty = None;
            v.pending.clear();
            v.known.clear();
            v.seq = 0;
            let _ = reply.try_send(Frame::default());
            return;
        }
        let [x, _, z] = self.pose.xyz;
        let bot = (x.floor() as i32 >> 4, z.floor() as i32 >> 4);
        let center = req
            .center
            .filter(|c| self.world.chunks.contains_key(c))
            .unwrap_or(bot);
        let r = req.radius.clamp(1, 12) as i32;
        let near = |(x, z): Column| (x - center.0).abs() <= r && (z - center.1).abs() <= r;
        let loaded: HashSet<_> = self
            .world
            .chunks
            .keys()
            .copied()
            .filter(|&p| near(p))
            .collect();
        v.seq += 1;
        let mut f = Frame {
            lookup: Some(|id| {
                let b = crate::registry::block_info(id);
                if b.is_air() { "air" } else { b.name }
            }),
            seq: v.seq,
            dimension: "minecraft:overworld".into(),
            xyz: self.pose.xyz,
            angles: self.pose.angles,
            health: self.health,
            food: self.food,
            activity: if self.pending_break.is_some() {
                "Mining"
            } else if !self.stepper.waypoints.is_empty() {
                "Moving"
            } else if self.active_lease.is_some() {
                "Working"
            } else {
                "Idle"
            }
            .into(),
            target: self
                .pending_break
                .as_ref()
                .map(|p| p.pos)
                .or(self.path_target),
            path: self.stepper.waypoints.iter().copied().take(256).collect(),
            entities: self
                .entities
                .by_id
                .values()
                .filter(|e| near((e.xyz[0].floor() as i32 >> 4, e.xyz[2].floor() as i32 >> 4)))
                .take(1024)
                .map(|e| (e.id, e.xyz, e.is_hostile, e.is_item))
                .collect(),
            loaded: loaded.iter().copied().collect(),
            removed: v.known.difference(&loaded).copied().collect(),
            ..Default::default()
        };
        let dirty = self.world.view_dirty.get_or_insert_with(Default::default);
        v.pending.retain(|&(x, _, z)| loaded.contains(&(x, z)));
        for (x, y, z) in dirty.drain() {
            if loaded.contains(&(x, z)) {
                v.pending.insert((x, y, z));
            }
        }
        for &(x, z) in loaded.difference(&v.known) {
            let col = &self.world.chunks[&(x, z)];
            for (i, s) in col.sections.iter().enumerate() {
                if !matches!(s, SectionStorage::Uniform(0)) {
                    v.pending.insert((x, (col.min_y >> 4) + i as i32, z));
                }
            }
        }
        v.known = loaded;
        // One outstanding request. Keep edits queued until this section is actually copied.
        let mut batch: Vec<_> = v.pending.iter().copied().collect();
        batch.sort_unstable_by_key(|&(x, y, z)| {
            (x - center.0).abs()
                + (z - center.1).abs()
                + (y - (self.pose.xyz[1].floor() as i32 >> 4)).abs()
        });
        for key @ (x, y, z) in batch.into_iter().take(12) {
            v.pending.remove(&key);
            let col = &self.world.chunks[&(x, z)];
            let Some(s) = col.sections.get((y - (col.min_y >> 4)) as usize) else {
                continue;
            };
            let data = match s {
                SectionStorage::Uniform(id) => vec![*id],
                SectionStorage::Blocks(ids) => ids.to_vec(),
            };
            f.sections.push((key, data));
        }
        let _ = reply.try_send(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::{TcpListener, TcpStream},
        time::{Duration, Instant},
    };
    use viewer_protocol::{MAGIC, Request, attach, read, send};
    fn request(w: &mut WorkerState, s: &mut TcpStream, radius: u8) -> Frame {
        send(
            s,
            &Request {
                center: None,
                radius,
            },
        )
        .unwrap();
        let start = Instant::now();
        loop {
            w.view_tick();
            let mut byte = [0];
            if s.peek(&mut byte).is_ok() {
                return read(s).unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }
    #[test]
    fn live_snapshot_delta_pause_restore_and_detach() {
        let name = "SpectatorFixture";
        let mut w = fixture(name);
        w.world.chunks.insert(
            (-1, 0),
            crate::world::ChunkColumn {
                min_y: -16,
                sections: vec![SectionStorage::Uniform(1)],
            },
        );
        w.view_tick();
        assert!(w.world.view_dirty.is_none());
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let nonce = viewer_protocol::token();
        attach(name, l.local_addr().unwrap().port(), nonce.clone()).unwrap();
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut header = [0; 40];
        s.read_exact(&mut header).unwrap();
        assert_eq!(&header[..8], MAGIC);
        assert_eq!(&header[8..], nonce.as_bytes());
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let first = request(&mut w, &mut s, 4);
        assert_eq!(first.sections, vec![((-1, -1, 0), vec![1])]);
        assert!(!first.palette.is_empty());
        assert!(request(&mut w, &mut s, 4).sections.is_empty());
        assert!(w.world.set_block(-16, -16, 0, 0));
        assert_eq!(request(&mut w, &mut s, 4).sections[0].1[0], 0);
        assert_eq!(request(&mut w, &mut s, 0).seq, 0);
        assert!(w.world.view_dirty.is_none());
        assert_eq!(request(&mut w, &mut s, 4).seq, 1);
        w.world.chunks.clear();
        assert_eq!(request(&mut w, &mut s, 4).removed, vec![(-1, 0)]);
        drop(s);
        for _ in 0..100 {
            w.view_tick();
            if w.world.view_dirty.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("viewer did not detach");
    }

    fn fixture(name: &str) -> WorkerState {
        WorkerState::new(
            name,
            &super::super::BotRunConfig {
                host: "localhost".into(),
                port: 25565,
                identity: super::super::BotIdentity::Offline {
                    username: name.into(),
                },
                mode: Default::default(),
                tags: vec![],
            },
            None,
            tokio::sync::mpsc::unbounded_channel().0,
        )
    }
    #[test]
    #[ignore = "local timing measurement"]
    fn measure_view_tick() {
        let name = "TimingFixture";
        let mut w = fixture(name);
        for x in -4..=4 {
            for z in -4..=4 {
                w.world.chunks.insert(
                    (x, z),
                    crate::world::ChunkColumn {
                        min_y: -16,
                        sections: vec![SectionStorage::Blocks(Box::new([1; 4096]))],
                    },
                );
            }
        }
        let measure =
            |w: &mut WorkerState, label: &str, n: usize, mut socket: Option<&mut TcpStream>| {
                let mut times = Vec::new();
                let mut payload = 0;
                for i in 0..n {
                    if let Some(s) = socket.as_mut() {
                        send(
                            *s,
                            &Request {
                                center: None,
                                radius: 4,
                            },
                        )
                        .unwrap();
                    }
                    w.world.set_block(1, -16, 1, (i % 2) as u32);
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let seq = w.viewer.seq;
                    loop {
                        let start = Instant::now();
                        w.view_tick();
                        let elapsed = start.elapsed().as_nanos();
                        if socket.is_none() || w.viewer.seq != seq {
                            times.push(elapsed);
                            break;
                        }
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    if let Some(s) = socket.as_mut() {
                        let f: Frame = read(*s).unwrap();
                        payload += f.sections.len();
                    }
                }
                times.sort_unstable();
                eprintln!(
                    "{label}: {} ticks p95 {} ns p99 {} ns, {} sections",
                    n,
                    times[n * 95 / 100],
                    times[n * 99 / 100],
                    payload
                );
            };
        measure(&mut w, "closed", 10000, None);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        attach(
            name,
            l.local_addr().unwrap().port(),
            viewer_protocol::token(),
        )
        .unwrap();
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.set_nodelay(true).unwrap();
        s.read_exact(&mut [0; 40]).unwrap();
        measure(&mut w, "one dirty section per request", 300, Some(&mut s));
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        assert_eq!(request(&mut w, &mut s, 0).seq, 0);
        measure(&mut w, "paused", 10000, None);
        assert!(w.world.view_dirty.is_none());
    }
}
