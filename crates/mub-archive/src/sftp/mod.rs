pub mod client;
pub mod download;
pub mod store;

pub use client::{
    HostKeyPolicy, SftpClient, SftpCredentials, SftpEntry, join_remote_path, parent_remote_path,
};
pub use download::{
    SftpArchiveMode, SftpProgressEvent, detect_archive_mode, download_and_archive_from_sftp,
    download_remote_entries, format_sftp_eta, suggest_next_snapshot_label,
};
pub use store::{
    KnownHostEntry, SftpAuthKind, SftpKnownHostsStore, SftpServerConfig, SftpServerStore,
    normalize_sftp_host_and_port,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use tokio::sync::{Mutex, mpsc};
    use uuid::Uuid;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use crate::{
        ArchiveEngine, ArchiveProgressEvent, ArchiveRepoConfig, SohoBackupMode,
        init_local_soho_repo, list_soho_stats, restore_soho_snapshot,
    };
    use mub_base::error::MubError;

    #[test]
    fn normalize_sftp_host_and_port_handles_schemes_ports_and_ipv6() {
        assert_eq!(
            normalize_sftp_host_and_port("sftp://uk28.wisehosting.com:2022", 25624),
            ("uk28.wisehosting.com".into(), 2022)
        );
        assert_eq!(
            normalize_sftp_host_and_port("  SFTP://user@host.example.com:2022/files/ ", 22),
            ("host.example.com".into(), 2022)
        );
        assert_eq!(
            normalize_sftp_host_and_port("host.example.com:2022", 22),
            ("host.example.com".into(), 2022)
        );
        assert_eq!(
            normalize_sftp_host_and_port("play.example.com", 2022),
            ("play.example.com".into(), 2022)
        );
        assert_eq!(
            normalize_sftp_host_and_port("[::1]:2022", 22),
            ("::1".into(), 2022)
        );
        assert_eq!(
            normalize_sftp_host_and_port("play.example.com", 0),
            ("play.example.com".into(), 22)
        );
    }

    #[test]
    fn sftp_server_store_roundtrip_and_password_persistence() {
        let dir = std::env::temp_dir().join(format!("mub_sftp_store_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sftp_servers.json");

        let mut store = SftpServerStore::default();

        let mut s1 = SftpServerConfig::new(
            "SMP",
            "play.example.com",
            2022,
            "admin",
            SftpAuthKind::Password,
        );
        s1.remember_password = false;
        s1.saved_password = Some("should_not_persist".into());
        let id1 = s1.id.clone();

        let mut s2 = SftpServerConfig::new(
            "ArchiveBox",
            "10.0.0.5",
            22,
            "backup",
            SftpAuthKind::Password,
        );
        s2.remember_password = true;
        s2.saved_password = Some("secret123".into());
        let id2 = s2.id.clone();

        store.upsert(s1);
        store.upsert(s2);
        store.save(&file).unwrap();

        let loaded = SftpServerStore::load(&file).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        let l1 = loaded.get(&id1).unwrap();
        assert_eq!(l1.port, 2022);
        assert!(l1.saved_password.is_none());

        let l2 = loaded.find_by_name_or_id("archivebox").unwrap();
        assert_eq!(l2.id, id2);
        assert_eq!(l2.saved_password.as_deref(), Some("secret123"));

        let mut loaded_mut = loaded;
        assert!(loaded_mut.remove(&id1));
        assert_eq!(loaded_mut.servers.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sftp_known_hosts_store_lookup_trust_replace() {
        let dir = std::env::temp_dir().join(format!("mub_sftp_kh_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sftp_known_hosts.json");

        let mut kh = SftpKnownHostsStore::default();
        kh.trust_or_replace(KnownHostEntry {
            host: "MC.Example.COM".into(),
            port: 2022,
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:aaa".into(),
            first_seen_at: chrono::Utc::now(),
        });
        kh.save(&file).unwrap();

        let mut loaded = SftpKnownHostsStore::load(&file).unwrap();
        assert_eq!(
            loaded.lookup("mc.example.com", 2022).unwrap().fingerprint,
            "SHA256:aaa"
        );
        assert!(loaded.lookup("mc.example.com", 22).is_none());

        loaded.trust_or_replace(KnownHostEntry {
            host: "mc.example.com".into(),
            port: 2022,
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:bbb".into(),
            first_seen_at: chrono::Utc::now(),
        });
        assert_eq!(loaded.hosts.len(), 1);
        assert_eq!(
            loaded.lookup("mc.example.com", 2022).unwrap().fingerprint,
            "SHA256:bbb"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_archive_mode_and_next_day_label() {
        let mut tags = HashSet::new();
        assert_eq!(
            suggest_next_snapshot_label(&tags).len(),
            16 // YYYY-MM-DD_HH-MM
        );
        tags.insert("Day_09".into());
        tags.insert("Day_10".into());
        assert_eq!(suggest_next_snapshot_label(&tags), "Day_11");

        let multi_dim = vec![
            SftpEntry {
                name: "world".into(),
                path: "/world".into(),
                is_dir: true,
                is_symlink: false,
                size: 0,
                modified: None,
            },
            SftpEntry {
                name: "world_nether".into(),
                path: "/world_nether".into(),
                is_dir: true,
                is_symlink: false,
                size: 0,
                modified: None,
            },
        ];
        assert_eq!(
            detect_archive_mode(&multi_dim, &tags),
            SftpArchiveMode::SingleSnapshot {
                label: "Day_11".into()
            }
        );

        let zips = vec![
            SftpEntry {
                name: "Day_1.zip".into(),
                path: "/Day_1.zip".into(),
                is_dir: false,
                is_symlink: false,
                size: 100,
                modified: None,
            },
            SftpEntry {
                name: "Day_2.zip".into(),
                path: "/Day_2.zip".into(),
                is_dir: false,
                is_symlink: false,
                size: 100,
                modified: None,
            },
        ];
        assert_eq!(
            detect_archive_mode(&zips, &tags),
            SftpArchiveMode::PerItemScan
        );
    }

    // ---- In-process loopback SSH/SFTP test server ----

    #[derive(Clone, Default)]
    struct FaultInject {
        fail_first_conn_after_bytes: Option<u64>,
        fail_every_conn_after_bytes: Option<u64>,
        max_drop_conns: usize,
        conn_counter: Arc<AtomicUsize>,
        second_conn_first_offset: Arc<AtomicU64>,
    }

    struct TestSftpFs {
        root: PathBuf,
        next_handle: u64,
        dirs: HashMap<russh_sftp::protocol::SftpHandle, Vec<russh_sftp::protocol::File>>,
        files: HashMap<russh_sftp::protocol::SftpHandle, File>,
        conn_id: usize,
        bytes_served: u64,
        fail_after_bytes: Option<u64>,
        drop_tx: Option<tokio::sync::oneshot::Sender<()>>,
        second_conn_first_offset: Option<Arc<AtomicU64>>,
    }

    impl TestSftpFs {
        fn new(
            root: PathBuf,
            conn_id: usize,
            fail_after_bytes: Option<u64>,
            drop_tx: Option<tokio::sync::oneshot::Sender<()>>,
            second_conn_first_offset: Option<Arc<AtomicU64>>,
        ) -> Self {
            Self {
                root,
                next_handle: 1,
                dirs: HashMap::new(),
                files: HashMap::new(),
                conn_id,
                bytes_served: 0,
                fail_after_bytes,
                drop_tx,
                second_conn_first_offset,
            }
        }

        fn alloc_handle(&mut self) -> russh_sftp::protocol::SftpHandle {
            let h = format!("h{}", self.next_handle);
            self.next_handle += 1;
            h.into()
        }

        fn resolve_path(
            &self,
            raw: &str,
        ) -> std::result::Result<PathBuf, russh_sftp::protocol::StatusCode> {
            let trimmed = raw.trim().replace('\\', "/");
            let rel = trimmed.trim_start_matches('/');
            if rel.is_empty() || rel == "." {
                return Ok(self.root.clone());
            }
            let mut out = self.root.clone();
            for part in rel.split('/') {
                if part.is_empty() || part == "." {
                    continue;
                }
                if part == ".." {
                    return Err(russh_sftp::protocol::StatusCode::PermissionDenied);
                }
                out.push(part);
            }
            Ok(out)
        }
    }

    impl russh_sftp::server::Handler for TestSftpFs {
        type Error = russh_sftp::server::StatusReply;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported.into()
        }

        async fn realpath(
            &mut self,
            id: u32,
            path: String,
        ) -> std::result::Result<russh_sftp::protocol::Name, Self::Error> {
            let trimmed = path.trim().replace('\\', "/");
            let norm = if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
                "/".to_string()
            } else if trimmed.starts_with('/') {
                trimmed.trim_end_matches('/').to_string()
            } else {
                format!("/{}", trimmed.trim_end_matches('/'))
            };
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy(norm)],
            })
        }

        async fn stat(
            &mut self,
            id: u32,
            path: String,
        ) -> std::result::Result<russh_sftp::protocol::Attrs, Self::Error> {
            let p = self.resolve_path(&path)?;
            let meta =
                fs::metadata(&p).map_err(|_| russh_sftp::protocol::StatusCode::NoSuchFile)?;
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes::from(&meta),
            })
        }

        async fn lstat(
            &mut self,
            id: u32,
            path: String,
        ) -> std::result::Result<russh_sftp::protocol::Attrs, Self::Error> {
            self.stat(id, path).await
        }

        async fn opendir(
            &mut self,
            id: u32,
            path: String,
        ) -> std::result::Result<russh_sftp::protocol::Handle, Self::Error> {
            let p = self.resolve_path(&path)?;
            let rd = fs::read_dir(&p).map_err(|_| russh_sftp::protocol::StatusCode::NoSuchFile)?;
            let mut entries = Vec::new();
            for item in rd.flatten() {
                if let Ok(meta) = item.metadata() {
                    let name = item.file_name().to_string_lossy().to_string();
                    entries.push(russh_sftp::protocol::File::new(
                        name,
                        russh_sftp::protocol::FileAttributes::from(&meta),
                    ));
                }
            }
            let handle = self.alloc_handle();
            self.dirs.insert(handle.clone(), entries);
            Ok(russh_sftp::protocol::Handle { id, handle })
        }

        async fn readdir(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> std::result::Result<russh_sftp::protocol::Name, Self::Error> {
            let list = self
                .dirs
                .get_mut(&handle)
                .ok_or(russh_sftp::protocol::StatusCode::Failure)?;
            if list.is_empty() {
                return Err(russh_sftp::protocol::StatusCode::Eof.into());
            }
            let files = std::mem::take(list);
            Ok(russh_sftp::protocol::Name { id, files })
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            _pflags: russh_sftp::protocol::OpenFlags,
            _attrs: russh_sftp::protocol::FileAttributes,
        ) -> std::result::Result<russh_sftp::protocol::Handle, Self::Error> {
            let p = self.resolve_path(&filename)?;
            let file = File::open(&p).map_err(|_| russh_sftp::protocol::StatusCode::NoSuchFile)?;
            let handle = self.alloc_handle();
            self.files.insert(handle.clone(), file);
            Ok(russh_sftp::protocol::Handle { id, handle })
        }

        async fn fstat(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> std::result::Result<russh_sftp::protocol::Attrs, Self::Error> {
            let file = self
                .files
                .get(&handle)
                .ok_or(russh_sftp::protocol::StatusCode::Failure)?;
            let meta = file
                .metadata()
                .map_err(|_| russh_sftp::protocol::StatusCode::Failure)?;
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: russh_sftp::protocol::FileAttributes::from(&meta),
            })
        }

        async fn read(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
            offset: u64,
            len: u32,
        ) -> std::result::Result<russh_sftp::protocol::Data, Self::Error> {
            if self.conn_id == 2
                && let Some(slot) = &self.second_conn_first_offset
            {
                let _ = slot.compare_exchange(u64::MAX, offset, Ordering::SeqCst, Ordering::SeqCst);
            }
            if let Some(limit) = self.fail_after_bytes
                && self.bytes_served >= limit
            {
                if let Some(tx) = self.drop_tx.take() {
                    let _ = tx.send(());
                }
                std::future::pending::<()>().await;
            }
            let file = self
                .files
                .get_mut(&handle)
                .ok_or(russh_sftp::protocol::StatusCode::Failure)?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|_| russh_sftp::protocol::StatusCode::Failure)?;
            let max_chunk = if self.fail_after_bytes.is_some() {
                32 * 1024
            } else {
                256 * 1024
            };
            let mut buf = vec![0u8; (len as usize).min(max_chunk)];
            let n = file
                .read(&mut buf)
                .map_err(|_| russh_sftp::protocol::StatusCode::Failure)?;
            if n == 0 {
                return Err(russh_sftp::protocol::StatusCode::Eof.into());
            }
            self.bytes_served = self.bytes_served.saturating_add(n as u64);
            buf.truncate(n);
            Ok(russh_sftp::protocol::Data { id, data: buf })
        }

        async fn close(
            &mut self,
            id: u32,
            handle: russh_sftp::protocol::SftpHandle,
        ) -> std::result::Result<russh_sftp::protocol::Status, Self::Error> {
            self.dirs.remove(&handle);
            self.files.remove(&handle);
            Ok(russh_sftp::protocol::Status {
                id,
                status_code: russh_sftp::protocol::StatusCode::Ok,
                error_message: "Ok".into(),
                language_tag: "en-US".into(),
            })
        }
    }

    struct TestSshServer {
        root: PathBuf,
        fault: FaultInject,
    }

    struct TestSshSession {
        root: PathBuf,
        channels: Arc<Mutex<HashMap<russh::ChannelId, russh::Channel<russh::server::Msg>>>>,
        conn_id: usize,
        fault: FaultInject,
    }

    impl russh::server::Server for TestSshServer {
        type Handler = TestSshSession;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            let conn_id = self.fault.conn_counter.fetch_add(1, Ordering::SeqCst) + 1;
            TestSshSession {
                root: self.root.clone(),
                channels: Arc::new(Mutex::new(HashMap::new())),
                conn_id,
                fault: self.fault.clone(),
            }
        }
    }

    impl russh::server::Handler for TestSshSession {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> std::result::Result<russh::server::Auth, Self::Error> {
            if user == "mcadmin" && password == "secret" {
                Ok(russh::server::Auth::Accept)
            } else {
                Ok(russh::server::Auth::reject())
            }
        }

        async fn channel_open_session(
            &mut self,
            channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> std::result::Result<(), Self::Error> {
            let cid = channel.id();
            self.channels.lock().await.insert(cid, channel);
            reply.accept().await;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel_id: russh::ChannelId,
            name: &str,
            session: &mut russh::server::Session,
        ) -> std::result::Result<(), Self::Error> {
            if name == "sftp"
                && let Some(ch) = self.channels.lock().await.remove(&channel_id)
            {
                let _ = session.channel_success(channel_id);
                let sess_handle = session.handle();
                let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
                let fail_after_bytes = if let Some(limit) = self.fault.fail_every_conn_after_bytes {
                    if self.fault.max_drop_conns == 0 || self.conn_id <= self.fault.max_drop_conns {
                        Some(limit)
                    } else {
                        None
                    }
                } else if self.conn_id == 1 {
                    self.fault.fail_first_conn_after_bytes
                } else {
                    None
                };
                let fs_handler = TestSftpFs::new(
                    self.root.clone(),
                    self.conn_id,
                    fail_after_bytes,
                    Some(drop_tx),
                    Some(Arc::clone(&self.fault.second_conn_first_offset)),
                );
                let sftp_task = tokio::spawn(async move {
                    russh_sftp::server::run(ch.into_stream(), fs_handler).await;
                });
                tokio::spawn(async move {
                    if drop_rx.await.is_ok() {
                        sftp_task.abort();
                        let _ = sess_handle.close(channel_id).await;
                        let _ = sess_handle
                            .disconnect(
                                russh::Disconnect::ConnectionLost,
                                "simulated drop".into(),
                                "en".into(),
                            )
                            .await;
                    }
                });
                return Ok(());
            }
            let _ = session.channel_failure(channel_id);
            Ok(())
        }
    }

    fn dir_has_any_entries(path: &Path) -> bool {
        fs::read_dir(path)
            .map(|mut rd| rd.next().is_some())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn end_to_end_loopback_sftp_tofu_download_and_soho_backup() {
        use russh::server::Server as _;

        let dir = std::env::temp_dir().join(format!("mub_sftp_e2e_{}", Uuid::new_v4()));
        let remote_root = dir.join("remote_server");
        let plain_dl = dir.join("plain_dl");
        let soho_repo = dir.join("soho_repo");
        let staging = dir.join("archive_stage");
        let restored = dir.join("restored");

        fs::create_dir_all(remote_root.join("world").join("region")).unwrap();
        fs::create_dir_all(
            remote_root
                .join("world_nether")
                .join("DIM-1")
                .join("region"),
        )
        .unwrap();
        let region_bytes: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(
            remote_root.join("world").join("level.dat"),
            b"overworld-level",
        )
        .unwrap();
        fs::write(
            remote_root.join("world").join("region").join("r.0.0.mca"),
            &region_bytes,
        )
        .unwrap();
        fs::write(
            remote_root
                .join("world_nether")
                .join("DIM-1")
                .join("region")
                .join("r.0.0.mca"),
            b"nether-mca",
        )
        .unwrap();

        let host_key = russh::keys::PrivateKey::random(
            &mut russh::keys::key::safe_rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let expected_fp = host_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();

        let mut srv_cfg = russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(50),
            ..Default::default()
        };
        srv_cfg.keys.push(host_key);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut srv = TestSshServer {
            root: remote_root.clone(),
            fault: FaultInject::default(),
        };
        let srv_handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
        });

        // 1. Unknown host key -> SftpHostKeyUnknown
        let empty_kh = SftpKnownHostsStore::default();
        let unknown_res = SftpClient::connect(
            "127.0.0.1",
            port,
            "mcadmin",
            SftpCredentials::Password("secret".into()),
            HostKeyPolicy::CheckKnownHosts(empty_kh),
        )
        .await;
        let seen_fp = match unknown_res {
            Err(MubError::SftpHostKeyUnknown { fingerprint, .. }) => fingerprint,
            Ok(_) => panic!("expected SftpHostKeyUnknown, got Ok"),
            Err(other) => panic!("expected SftpHostKeyUnknown, got {other:?}"),
        };
        assert_eq!(seen_fp, expected_fp);
        assert!(seen_fp.starts_with("SHA256:"));

        // 2. Wrong stored host key -> SftpHostKeyMismatch
        let mut bad_kh = SftpKnownHostsStore::default();
        bad_kh.trust_or_replace(KnownHostEntry {
            host: "127.0.0.1".into(),
            port,
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:wrong".into(),
            first_seen_at: chrono::Utc::now(),
        });
        let mismatch_res = SftpClient::connect(
            "127.0.0.1",
            port,
            "mcadmin",
            SftpCredentials::Password("secret".into()),
            HostKeyPolicy::CheckKnownHosts(bad_kh),
        )
        .await;
        assert!(matches!(
            mismatch_res,
            Err(MubError::SftpHostKeyMismatch { .. })
        ));

        // 3. Trusted host key -> connect + list_dir
        let mut good_kh = SftpKnownHostsStore::default();
        good_kh.trust_or_replace(KnownHostEntry {
            host: "127.0.0.1".into(),
            port,
            algorithm: "ssh-ed25519".into(),
            fingerprint: seen_fp,
            first_seen_at: chrono::Utc::now(),
        });
        let client = Arc::new(
            SftpClient::connect(
                "127.0.0.1",
                port,
                "mcadmin",
                SftpCredentials::Password("secret".into()),
                HostKeyPolicy::CheckKnownHosts(good_kh),
            )
            .await
            .unwrap(),
        );

        let root_entries = client.list_dir("/").await.unwrap();
        let names: Vec<&str> = root_entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["world", "world_nether"]);

        // 4. Plain recursive download to folder
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (ptx, _prx) = mpsc::unbounded_channel();
        download_remote_entries(
            Arc::clone(&client),
            vec!["/world".into()],
            plain_dl.clone(),
            4,
            pause.clone(),
            cancel.clone(),
            ptx,
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read(plain_dl.join("world").join("level.dat")).unwrap(),
            b"overworld-level"
        );
        assert_eq!(
            fs::read(plain_dl.join("world").join("region").join("r.0.0.mca")).unwrap(),
            region_bytes
        );

        // 5. Download & Archive into Soho + staging cleanup + restore verification
        init_local_soho_repo(&soho_repo).unwrap();
        let mut cfg = ArchiveRepoConfig::new_soho(
            "sftp_soho",
            "sftp_soho",
            Some(soho_repo.clone()),
            SohoBackupMode::Zstd,
            None,
        );
        cfg.engine = ArchiveEngine::Soho;
        let (atx, mut arx) = mpsc::unbounded_channel();
        download_and_archive_from_sftp(
            Arc::clone(&client),
            vec!["/world".into(), "/world_nether".into()],
            SftpArchiveMode::SingleSnapshot {
                label: "Day_01".into(),
            },
            HashSet::new(),
            cfg,
            dir.join("tools"),
            staging.clone(),
            4,
            pause,
            cancel,
            atx,
        )
        .await;

        let mut completed = false;
        while let Ok(ev) = arx.try_recv() {
            if let ArchiveProgressEvent::Completed {
                processed,
                cancelled,
                ..
            } = ev
            {
                assert_eq!(processed, 1);
                assert!(!cancelled);
                completed = true;
            }
        }
        assert!(completed, "Expected ArchiveProgressEvent::Completed");
        assert!(
            !dir_has_any_entries(&staging),
            "Expected SFTP staging dir to be cleaned up"
        );

        let stats = list_soho_stats(&soho_repo).unwrap();
        assert_eq!(stats.snapshots.len(), 1);
        assert_eq!(stats.snapshots[0].id, "Day_01");

        restore_soho_snapshot(&soho_repo, "Day_01", &restored, false, None).unwrap();
        assert_eq!(
            fs::read(restored.join("world").join("level.dat")).unwrap(),
            b"overworld-level"
        );
        assert_eq!(
            fs::read(restored.join("world").join("region").join("r.0.0.mca")).unwrap(),
            region_bytes
        );
        assert_eq!(
            fs::read(
                restored
                    .join("world_nether")
                    .join("DIM-1")
                    .join("region")
                    .join("r.0.0.mca")
            )
            .unwrap(),
            b"nether-mca"
        );

        let _ = client.disconnect().await;
        srv_handle.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    fn create_test_world_zip(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let f = File::create(path).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[tokio::test]
    async fn sftp_download_auto_reconnects_and_resumes_from_offset() {
        use russh::server::Server as _;

        let dir = std::env::temp_dir().join(format!("mub_sftp_resume_{}", Uuid::new_v4()));
        let remote_root = dir.join("remote_server");
        let dest = dir.join("downloads");
        fs::create_dir_all(&remote_root).unwrap();

        let payload: Vec<u8> = (0..(512 * 1024))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        fs::write(remote_root.join("big.zip"), &payload).unwrap();

        let host_key = russh::keys::PrivateKey::random(
            &mut russh::keys::key::safe_rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let mut srv_cfg = russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(50),
            ..Default::default()
        };
        srv_cfg.keys.push(host_key);

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let second_conn_first_offset = Arc::new(AtomicU64::new(u64::MAX));
        let fault = FaultInject {
            fail_first_conn_after_bytes: Some(128 * 1024),
            conn_counter: Arc::clone(&conn_counter),
            second_conn_first_offset: Arc::clone(&second_conn_first_offset),
            ..Default::default()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut srv = TestSshServer {
            root: remote_root.clone(),
            fault,
        };
        let srv_handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
        });

        let client = Arc::new(
            SftpClient::connect(
                "127.0.0.1",
                port,
                "mcadmin",
                SftpCredentials::Password("secret".into()),
                HostKeyPolicy::AcceptAny,
            )
            .await
            .unwrap(),
        );

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let out_paths = download_remote_entries(
            Arc::clone(&client),
            vec!["/big.zip".into()],
            dest.clone(),
            2,
            pause,
            cancel,
            ptx,
        )
        .await
        .unwrap();

        let mut logs = Vec::new();
        while let Ok(ev) = prx.try_recv() {
            if let SftpProgressEvent::Log(msg) = ev {
                logs.push(msg);
            }
        }

        assert_eq!(out_paths.len(), 1);
        assert!(
            conn_counter.load(Ordering::SeqCst) >= 2,
            "expected SftpClient to reconnect; logs={logs:?}"
        );
        let resumed_offset = second_conn_first_offset.load(Ordering::SeqCst);
        assert!(
            resumed_offset > 0 && resumed_offset < payload.len() as u64,
            "expected resume from non-zero offset, got {resumed_offset}; logs={logs:?}"
        );
        assert_eq!(fs::read(dest.join("big.zip")).unwrap(), payload);
        assert!(!dest.join("big.zip.mub_part").exists());
        assert!(
            logs.iter()
                .any(|l| l.contains("reconnecting") && l.contains("resuming from")),
            "expected reconnect/resume log line, got {logs:?}"
        );

        let _ = client.disconnect().await;
        srv_handle.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sftp_per_item_scan_downloads_and_archives_zips_one_by_one() {
        use russh::server::Server as _;

        let dir = std::env::temp_dir().join(format!("mub_sftp_per_item_{}", Uuid::new_v4()));
        let remote_root = dir.join("remote_server");
        let soho_repo = dir.join("soho_repo");
        let staging = dir.join("archive_stage");
        fs::create_dir_all(&remote_root).unwrap();

        create_test_world_zip(
            &remote_root.join("Day_1.zip"),
            &[
                ("world/level.dat", b"level-day-1"),
                ("world/region/r.0.0.mca", &[0x11u8; 4096]),
            ],
        );
        create_test_world_zip(
            &remote_root.join("Day_2.zip"),
            &[
                ("world/level.dat", b"level-day-2"),
                ("world/region/r.0.0.mca", &[0x22u8; 4096]),
            ],
        );

        let host_key = russh::keys::PrivateKey::random(
            &mut russh::keys::key::safe_rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let mut srv_cfg = russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(50),
            ..Default::default()
        };
        srv_cfg.keys.push(host_key);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut srv = TestSshServer {
            root: remote_root.clone(),
            fault: FaultInject::default(),
        };
        let srv_handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
        });

        let client = Arc::new(
            SftpClient::connect(
                "127.0.0.1",
                port,
                "mcadmin",
                SftpCredentials::Password("secret".into()),
                HostKeyPolicy::AcceptAny,
            )
            .await
            .unwrap(),
        );

        init_local_soho_repo(&soho_repo).unwrap();
        let mut cfg = ArchiveRepoConfig::new_soho(
            "sftp_per_item",
            "sftp_per_item",
            Some(soho_repo.clone()),
            SohoBackupMode::Zstd,
            None,
        );
        cfg.engine = ArchiveEngine::Soho;
        cfg.min_free_gb = 0.0;

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (atx, mut arx) = mpsc::unbounded_channel();

        download_and_archive_from_sftp(
            Arc::clone(&client),
            vec!["/Day_1.zip".into(), "/Day_2.zip".into()],
            SftpArchiveMode::PerItemScan,
            HashSet::new(),
            cfg,
            dir.join("tools"),
            staging.clone(),
            2,
            pause,
            cancel,
            atx,
        )
        .await;

        let mut completed_events = Vec::new();
        let mut errors = Vec::new();
        while let Ok(ev) = arx.try_recv() {
            match ev {
                ArchiveProgressEvent::Completed {
                    processed,
                    cancelled,
                    ..
                } => completed_events.push((processed, cancelled)),
                ArchiveProgressEvent::Error(e) => errors.push(e),
                _ => {}
            }
        }

        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(
            completed_events,
            vec![(2, false)],
            "expected exactly one Completed event with processed=2"
        );
        assert!(
            !dir_has_any_entries(&staging),
            "expected staging directory to be empty after per-item archiving"
        );

        let stats = list_soho_stats(&soho_repo).unwrap();
        let snap_ids: HashSet<String> = stats.snapshots.into_iter().map(|s| s.id).collect();
        assert_eq!(snap_ids.len(), 2, "expected 2 snapshots, got {snap_ids:?}");
        assert!(snap_ids.contains("Day_1"), "missing Day_1 in {snap_ids:?}");
        assert!(snap_ids.contains("Day_2"), "missing Day_2 in {snap_ids:?}");

        let _ = client.disconnect().await;
        srv_handle.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sftp_download_survives_more_than_six_drops_when_making_progress() {
        use russh::server::Server as _;

        let dir = std::env::temp_dir().join(format!("mub_sftp_many_drops_{}", Uuid::new_v4()));
        let remote_root = dir.join("remote_server");
        let dest = dir.join("downloads");
        fs::create_dir_all(&remote_root).unwrap();

        let payload: Vec<u8> = (0..(1280 * 1024))
            .map(|i| ((i * 29 + 13) % 251) as u8)
            .collect();
        fs::write(remote_root.join("archive.zip"), &payload).unwrap();

        let host_key = russh::keys::PrivateKey::random(
            &mut russh::keys::key::safe_rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let mut srv_cfg = russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(20),
            ..Default::default()
        };
        srv_cfg.keys.push(host_key);

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let fault = FaultInject {
            fail_every_conn_after_bytes: Some(128 * 1024),
            max_drop_conns: 8,
            conn_counter: Arc::clone(&conn_counter),
            second_conn_first_offset: Arc::new(AtomicU64::new(u64::MAX)),
            ..Default::default()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut srv = TestSshServer {
            root: remote_root.clone(),
            fault,
        };
        let srv_handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
        });

        let client = Arc::new(
            SftpClient::connect(
                "127.0.0.1",
                port,
                "mcadmin",
                SftpCredentials::Password("secret".into()),
                HostKeyPolicy::AcceptAny,
            )
            .await
            .unwrap(),
        );

        let policy = download::RetryPolicy {
            max_stalled_retries: 6,
            progress_reset_bytes: 64 * 1024,
            base_backoff: std::time::Duration::from_millis(10),
            max_backoff: std::time::Duration::from_millis(50),
        };
        let pause = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let bytes_done = AtomicU64::new(0);
        let resumed_bytes = AtomicU64::new(0);
        let current_file = tokio::sync::Mutex::new(String::new());
        let (ptx, mut prx) = mpsc::unbounded_channel();

        let ok = download::download_single_file_with_policy(
            &client,
            "/archive.zip",
            &dest.join("archive.zip"),
            payload.len() as u64,
            policy,
            &pause,
            &cancel,
            &bytes_done,
            &resumed_bytes,
            &current_file,
            &ptx,
        )
        .await
        .unwrap();
        assert!(ok);
        assert_eq!(fs::read(dest.join("archive.zip")).unwrap(), payload);
        assert!(!dest.join("archive.zip.mub_part").exists());
        assert!(
            conn_counter.load(Ordering::SeqCst) >= 9,
            "expected at least 9 connections (initial + 8 reconnects), got {}",
            conn_counter.load(Ordering::SeqCst)
        );

        let mut logs = Vec::new();
        while let Ok(ev) = prx.try_recv() {
            if let SftpProgressEvent::Log(msg) = ev {
                logs.push(msg);
            }
        }
        assert!(
            logs.iter().any(|l| l.contains("retry budget reset")),
            "expected retry budget reset log line, got {logs:?}"
        );

        let _ = client.disconnect().await;
        srv_handle.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sftp_download_fails_after_six_stalled_reconnects() {
        use russh::server::Server as _;

        let dir = std::env::temp_dir().join(format!("mub_sftp_stalled_{}", Uuid::new_v4()));
        let remote_root = dir.join("remote_server");
        let dest = dir.join("downloads");
        fs::create_dir_all(&remote_root).unwrap();
        fs::write(remote_root.join("stuck.zip"), vec![0x42u8; 256 * 1024]).unwrap();

        let host_key = russh::keys::PrivateKey::random(
            &mut russh::keys::key::safe_rng(),
            russh::keys::Algorithm::Ed25519,
        )
        .unwrap();
        let mut srv_cfg = russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(20),
            ..Default::default()
        };
        srv_cfg.keys.push(host_key);

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let fault = FaultInject {
            fail_every_conn_after_bytes: Some(0),
            max_drop_conns: 0,
            conn_counter: Arc::clone(&conn_counter),
            second_conn_first_offset: Arc::new(AtomicU64::new(u64::MAX)),
            ..Default::default()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut srv = TestSshServer {
            root: remote_root.clone(),
            fault,
        };
        let srv_handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(Arc::new(srv_cfg), &listener).await;
        });

        let client = Arc::new(
            SftpClient::connect(
                "127.0.0.1",
                port,
                "mcadmin",
                SftpCredentials::Password("secret".into()),
                HostKeyPolicy::AcceptAny,
            )
            .await
            .unwrap(),
        );

        let policy = download::RetryPolicy {
            max_stalled_retries: 6,
            progress_reset_bytes: 64 * 1024,
            base_backoff: std::time::Duration::from_millis(10),
            max_backoff: std::time::Duration::from_millis(50),
        };
        let pause = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let bytes_done = AtomicU64::new(0);
        let resumed_bytes = AtomicU64::new(0);
        let current_file = tokio::sync::Mutex::new(String::new());
        let (ptx, _prx) = mpsc::unbounded_channel();

        let err = download::download_single_file_with_policy(
            &client,
            "/stuck.zip",
            &dest.join("stuck.zip"),
            256 * 1024,
            policy,
            &pause,
            &cancel,
            &bytes_done,
            &resumed_bytes,
            &current_file,
            &ptx,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Read failed for '/stuck.zip' after 6 reconnect attempt(s)"),
            "unexpected error: {msg}"
        );
        assert_eq!(conn_counter.load(Ordering::SeqCst), 7);

        let _ = client.disconnect().await;
        srv_handle.abort();
        let _ = fs::remove_dir_all(&dir);
    }
}
