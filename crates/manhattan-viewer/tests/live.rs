//! Run explicitly on a desktop with a GPU. Uses a synthetic world and no game account.
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    process::{Command as Process, Stdio},
    time::Duration,
};
use viewer_protocol::*;
#[test]
#[ignore = "needs a native display and GPU"]
fn two_live_windows() {
    let mut child = Process::new(env!("CARGO_BIN_EXE_manhattan-viewer"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let port: u16 = lines
        .next()
        .unwrap()
        .unwrap()
        .strip_prefix("ready ")
        .unwrap()
        .parse()
        .unwrap();
    let mut sockets = vec![];
    for key in ["one", "two"] {
        let nonce = token();
        send(
            &mut input,
            &Command::Open(Open {
                key: key.into(),
                name: key.into(),
                nonce: nonce.clone(),
                fps: 30,
                background: 10,
                radius: 4,
                versions: std::env::temp_dir().join("no-viewer-assets"),
            }),
        )
        .unwrap();
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        socket.write_all(MAGIC).unwrap();
        socket.write_all(nonce.as_bytes()).unwrap();
        sockets.push(socket);
    }
    for seq in 1..=15 {
        for sock in &mut sockets {
            let req: Request = read(sock).unwrap();
            assert_eq!(req.radius, 4);
            let mut frame = Frame {
                seq,
                xyz: [8., 16., 3.],
                angles: [0., 20.],
                loaded: vec![(0, 0)],
                health: 20.,
                food: 20,
                activity: "Testing".into(),
                ..Default::default()
            };
            if seq == 1 {
                frame.palette.push((1, "grass_block".into()));
                frame.sections.push(((0, 0, 0), vec![1]));
            }
            if seq == 6 {
                let mut cells = vec![0; 4096];
                cells[8 + 16 * 8] = 1;
                frame.sections.push(((0, 1, 0), cells));
            }
            send(sock, &frame).unwrap();
        }
    }
    for key in ["two", "one"] {
        send(&mut input, &Command::Close(key.into())).unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), format!("closed {key}"));
    }
    send(&mut input, &Command::Quit).unwrap();
    assert!(child.wait().unwrap().success());
}
