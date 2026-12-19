//! Wire v1. Keep both workspaces' copies byte-identical.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::TcpStream,
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Mutex, OnceLock,
    },
    time::Duration,
};
pub const MAGIC: &[u8; 8] = b"MUBVIEW1";
pub const CAP: &str = "MUB_VIEWER_V1";
pub type Column = (i32, i32);
pub type Block = (i32, i32, i32);
pub fn token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Request {
    pub center: Option<Column>,
    pub radius: u8,
}
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Frame {
    // Resolve palette names on the I/O thread rather than in the simulation.
    #[serde(skip)]
    pub lookup: Option<fn(u32) -> &'static str>,
    pub seq: u64,
    pub dimension: String,
    pub xyz: [f64; 3],
    pub angles: [f32; 2],
    pub health: f32,
    pub food: i32,
    pub activity: String,
    pub target: Option<Block>,
    pub path: Vec<Block>,
    pub entities: Vec<(i32, [f64; 3], bool, bool)>,
    pub loaded: Vec<Column>,
    pub removed: Vec<Column>,
    pub sections: Vec<(Block, Vec<u32>)>,
    pub palette: Vec<(u32, String)>,
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Open {
    pub key: String,
    pub name: String,
    pub nonce: String,
    pub radius: u8,
    pub fps: u16,
    pub background: u16,
    pub versions: std::path::PathBuf,
}
#[derive(Serialize, Deserialize, Debug)]
pub enum Command {
    Open(Open),
    Focus(String),
    Close(String),
    Quit,
}
pub fn send(w: &mut impl Write, x: &impl Serialize) -> io::Result<()> {
    let bytes = postcard::to_allocvec(x).map_err(io::Error::other)?;
    if bytes.len() > 4 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}
pub fn read<T: serde::de::DeserializeOwned>(r: &mut impl Read) -> io::Result<T> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n > 4 << 20 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    postcard::from_bytes(&b).map_err(io::Error::other)
}
pub type Demand = (Request, SyncSender<Frame>);
type Link = Receiver<Demand>;
type Registry = Mutex<HashMap<String, (String, SyncSender<Link>)>>;
fn registry() -> &'static Registry {
    static REG: OnceLock<Registry> = OnceLock::new();
    REG.get_or_init(Default::default)
}
pub struct Subscriber {
    name: String,
    id: String,
    incoming: Receiver<Link>,
    current: Option<Link>,
}
impl Subscriber {
    pub fn register(name: &str) -> Self {
        let (tx, incoming) = mpsc::sync_channel(2);
        let id = token();
        registry()
            .lock()
            .unwrap()
            .insert(name.into(), (id.clone(), tx));
        Self {
            name: name.into(),
            id,
            incoming,
            current: None,
        }
    }
    pub fn poll(&mut self) -> (bool, Option<Demand>) {
        let mut reset = false;
        while let Ok(link) = self.incoming.try_recv() {
            self.current = Some(link);
            reset = true;
        }
        if let Some(rx) = &self.current {
            match rx.try_recv() {
                Ok(d) => return (reset, Some(d)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.current = None;
                    reset = true
                }
                _ => {}
            }
        }
        (reset, None)
    }
}
impl Drop for Subscriber {
    fn drop(&mut self) {
        let mut r = registry().lock().unwrap();
        if r.get(&self.name).is_some_and(|x| x.0 == self.id) {
            r.remove(&self.name);
        }
    }
}
pub fn attach(name: &str, port: u16, nonce: String) -> io::Result<()> {
    if nonce.len() != 32 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    registry()
        .lock()
        .unwrap()
        .get(name)
        .ok_or(io::ErrorKind::NotFound)?
        .1
        .try_send(rx)
        .map_err(|_| io::ErrorKind::WouldBlock)?;
    std::thread::spawn(move || {
        let _ = serve(port, nonce, tx);
    });
    Ok(())
}
fn serve(port: u16, nonce: String, tx: SyncSender<Demand>) -> io::Result<()> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(3))?;
    s.set_nodelay(true)?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(MAGIC)?;
    s.write_all(nonce.as_bytes())?;
    let mut known = std::collections::HashSet::new();
    loop {
        let req: Request = read(&mut s)?;
        let (reply, rx) = mpsc::sync_channel(1);
        tx.send((req, reply))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        let mut frame = rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| io::ErrorKind::TimedOut)?;
        if frame.seq == 0 {
            known.clear();
        }
        if let Some(lookup) = frame.lookup {
            for (_, cells) in &frame.sections {
                for &id in cells {
                    if known.insert(id) {
                        frame.palette.push((id, lookup(id).to_owned()));
                    }
                }
            }
        }
        send(&mut s, &frame)?;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing() {
        let mut b = vec![];
        send(
            &mut b,
            &Frame {
                seq: 17,
                sections: vec![((-2, 3, 4), vec![4; 4096])],
                ..Default::default()
            },
        )
        .unwrap();
        let f: Frame = read(&mut b.as_slice()).unwrap();
        assert_eq!(f.sections[0].0, (-2, 3, 4));
        assert!(read::<Frame>(&mut &[255u8; 4][..]).is_err());
    }
}
