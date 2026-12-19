mod gpu;
mod terrain;
mod view;
use std::{
    collections::HashMap,
    io::{self, Read},
    net::{TcpListener, TcpStream},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use view::View;
use viewer_protocol::{Command, Frame, MAGIC, Request, read, send};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};
enum Message {
    Control(Command),
    Connected(String, TcpStream),
    Data(String, Box<Frame>),
    Lost(String),
}
type Proxy = EventLoopProxy<Message>;
fn stream(mut s: TcpStream, nonce: String, proxy: Proxy) -> mpsc::SyncSender<Request> {
    let (tx, rx) = mpsc::sync_channel::<Request>(1);
    std::thread::spawn(move || {
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
        while let Ok(req) = rx.recv() {
            if send(&mut s, &req).is_err() {
                break;
            }
            let Ok(frame) = read::<Frame>(&mut s) else {
                break;
            };
            if proxy
                .send_event(Message::Data(nonce.clone(), Box::new(frame)))
                .is_err()
            {
                return;
            }
        }
        let _ = proxy.send_event(Message::Lost(nonce));
    });
    tx
}
struct App {
    proxy: Proxy,
    gpu: Option<gpu::Gpu>,
    windows: HashMap<WindowId, View>,
    early: HashMap<String, (Instant, TcpStream)>,
}
impl App {
    fn open(&mut self, el: &ActiveEventLoop, o: viewer_protocol::Open) -> anyhow::Result<()> {
        let w = Arc::new(
            el.create_window(
                Window::default_attributes()
                    .with_title(format!("{} · Manhattan", o.name))
                    .with_inner_size(winit::dpi::LogicalSize::new(960, 600)),
            )?,
        );
        if self.gpu.is_none() {
            self.gpu = Some(pollster::block_on(gpu::Gpu::new(w.clone(), &o.versions))?);
        }
        let mut v = View::new(w, o, self.gpu.as_ref().unwrap())?;
        if let Some((_, s)) = self.early.remove(&v.options.nonce) {
            v.link = Some(stream(s, v.options.nonce.clone(), self.proxy.clone()));
        }
        self.windows.insert(v.win.id(), v);
        Ok(())
    }
    fn close(&mut self, id: WindowId, failed: bool) {
        if let Some(v) = self.windows.remove(&id) {
            println!(
                "{} {}",
                if failed { "failed" } else { "closed" },
                v.options.key
            );
        }
    }
}
impl ApplicationHandler<Message> for App {
    fn resumed(&mut self, _: &ActiveEventLoop) {}
    fn user_event(&mut self, el: &ActiveEventLoop, event: Message) {
        match event {
            Message::Control(Command::Quit) => el.exit(),
            Message::Control(Command::Open(o)) => {
                let key = o.key.clone();
                if let Err(e) = self.open(el, o) {
                    eprintln!("Viewer failed: {e}");
                    println!("failed {key}");
                }
            }
            Message::Control(Command::Focus(key)) => {
                if let Some(v) = self.windows.values_mut().find(|v| v.options.key == key) {
                    v.win.set_minimized(false);
                    v.win.focus_window();
                    v.hidden = false;
                }
            }
            Message::Control(Command::Close(key)) => {
                if let Some((&id, _)) = self.windows.iter().find(|(_, v)| v.options.key == key) {
                    self.close(id, false);
                }
            }
            Message::Connected(n, s) => {
                if let Some(v) = self.windows.values_mut().find(|v| v.options.nonce == n) {
                    if v.link.is_none() {
                        v.link = Some(stream(s, n, self.proxy.clone()));
                    }
                } else if self.early.len() < 32 {
                    self.early.insert(n, (Instant::now(), s));
                }
            }
            Message::Data(n, f) => {
                if let Some((&id, v)) = self.windows.iter_mut().find(|(_, v)| v.options.nonce == n)
                {
                    if !v.accept(self.gpu.as_ref().unwrap(), *f) {
                        self.close(id, true);
                    }
                }
            }
            Message::Lost(n) => {
                if let Some((&id, _)) = self.windows.iter().find(|(_, v)| v.options.nonce == n) {
                    self.close(id, true);
                }
            }
        }
    }
    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            self.close(id, false);
            return;
        }
        if let Some(v) = self.windows.get_mut(&id) {
            v.event(self.gpu.as_ref().unwrap(), event);
        }
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let mut next = None;
        let mut failed = vec![];
        self.early
            .retain(|_, (time, _)| time.elapsed() < Duration::from_secs(10));
        for (&id, v) in &mut self.windows {
            if v.link.is_none() && v.created.elapsed() > Duration::from_secs(15) {
                failed.push(id);
                continue;
            }
            if v.hidden || v.win.is_minimized() == Some(true) {
                v.pause();
                continue;
            }
            if v.next <= Instant::now() {
                v.draw(self.gpu.as_ref().unwrap());
            }
            next = Some(v.next.min(next.unwrap_or(v.next)));
        }
        for id in failed {
            self.close(id, true);
        }
        el.set_control_flow(
            next.map(ControlFlow::WaitUntil)
                .unwrap_or(ControlFlow::Wait),
        );
    }
}
fn main() -> anyhow::Result<()> {
    let el = EventLoop::<Message>::with_user_event().build()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    println!("ready {}", listener.local_addr()?.port());
    let proxy = el.create_proxy();
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Ok(cmd) = read::<Command>(&mut stdin) {
            if proxy.send_event(Message::Control(cmd)).is_err() {
                return;
            }
        }
        let _ = proxy.send_event(Message::Control(Command::Quit));
    });
    let proxy = el.create_proxy();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let mut header = [0; 40];
            if s.read_exact(&mut header).is_err() || &header[..8] != MAGIC {
                continue;
            }
            if let Ok(n) = std::str::from_utf8(&header[8..]) {
                if proxy
                    .send_event(Message::Connected(n.to_owned(), s))
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build_global();
    let mut app = App {
        proxy: el.create_proxy(),
        gpu: None,
        windows: Default::default(),
        early: Default::default(),
    };
    el.run_app(&mut app)?;
    Ok(())
}
