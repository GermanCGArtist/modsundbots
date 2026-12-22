//! Bots a server admits without a Minecraft account (Manhattan's Fleet mod, `/fleet bots`).
//!
//! The server writes a pairing file with one shared secret and its bot names. Importing it creates
//! the accounts; the secret goes to `fleet_bots.json` next to `accounts.json`, never into the
//! account list.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use manhattan_engine::crypto::{FleetSecret, format_uuid_no_dashes, offline_uuid};
use manhattan_engine::parse_server_addr;
use serde::{Deserialize, Serialize};

use crate::account::{Account, AccountRole, AccountStore};
use crate::store_file::{self, FileLock};

#[derive(Default, Serialize, Deserialize)]
struct SecretStore {
    /// `host:port` -> base64 of the 32-byte secret.
    servers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Pairing {
    format: u32,
    secret: String,
    bots: Vec<String>,
}

/// What an import changed.
#[derive(Debug)]
pub struct FleetImport {
    pub server: String,
    pub added: usize,
    pub kept: usize,
    /// Accounts of this server that its pairing file no longer lists.
    pub unlisted: Vec<String>,
}

impl std::fmt::Display for FleetImport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Fleet bots for {}: {} added, {} already there",
            self.server, self.added, self.kept
        )?;
        if !self.unlisted.is_empty() {
            write!(
                f,
                ". No longer registered on the server: {}",
                self.unlisted.join(", ")
            )?;
        }
        Ok(())
    }
}

fn secrets_file(accounts_path: &Path) -> PathBuf {
    accounts_path.with_file_name("fleet_bots.json")
}

fn decode_secret(raw: &str) -> Result<FleetSecret> {
    let bytes = BASE64
        .decode(raw.trim())
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .context("the Fleet bot secret is damaged; import the pairing file again")?;
    Ok(FleetSecret(bytes))
}

/// The form in which a server address is stored and compared: `host:port`, lower case.
pub fn fleet_server_key(addr: &str) -> Result<String> {
    let (host, port) = parse_server_addr(addr)?;
    let host = host.to_ascii_lowercase();
    Ok(if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    })
}

fn is_bot_name(name: &str) -> bool {
    name.strip_prefix('+').is_some_and(|rest| {
        (1..=15).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Read a server's pairing file, store its secret and add its bots to the accounts. Importing again
/// replaces the secret and adds new bots; it never removes an account.
pub fn import_fleet_bots(
    accounts_path: &Path,
    pairing_file: &Path,
    server_addr: &str,
) -> Result<FleetImport> {
    let server = fleet_server_key(server_addr)?;
    let raw = std::fs::read(pairing_file)
        .with_context(|| format!("could not read {}", pairing_file.display()))?;
    let pairing: Pairing =
        serde_json::from_slice(&raw).context("this is not a Fleet bot pairing file")?;
    ensure!(
        pairing.format == 1,
        "this pairing file has format {}; update the launcher",
        pairing.format
    );
    decode_secret(&pairing.secret)?;
    ensure!(!pairing.bots.is_empty(), "the pairing file lists no bots");
    if let Some(bad) = pairing.bots.iter().find(|n| !is_bot_name(n)) {
        bail!("the pairing file has an invalid bot name: {bad:?}");
    }

    // The secret first: accounts without one could not log in.
    let secrets = secrets_file(accounts_path);
    {
        let _lock = FileLock::acquire(&secrets)?;
        let mut store: SecretStore = store_file::load(&secrets)?;
        store.servers.insert(server.clone(), pairing.secret);
        store_file::save(&secrets, &store)?;
    }
    let (_, result) = AccountStore::update(accounts_path, |store| {
        let known: Vec<String> = store
            .accounts
            .iter()
            .filter(|a| a.fleet_server.as_deref() == Some(server.as_str()))
            .map(|a| a.username.clone())
            .collect();
        let mut added = 0;
        for name in &pairing.bots {
            if known.contains(name) {
                continue;
            }
            // Not `upsert`: the same bot name on another server has the same UUID.
            let mut acc = Account::new_offline(name, AccountRole::Bot);
            acc.mc_uuid = format_uuid_no_dashes(&offline_uuid(name));
            acc.fleet_server = Some(server.clone());
            store.accounts.push(acc);
            added += 1;
        }
        FleetImport {
            server: server.clone(),
            added,
            kept: pairing.bots.len() - added,
            unlisted: known
                .into_iter()
                .filter(|n| !pairing.bots.contains(n))
                .collect(),
        }
    })?;
    Ok(result)
}

/// The secret for `account`, but only for the server it belongs to.
pub(crate) fn fleet_secret(
    account: &Account,
    server_addr: &str,
    accounts_path: &Path,
) -> Result<FleetSecret> {
    let own = account
        .fleet_server
        .as_deref()
        .context("not a Fleet bot account")?;
    ensure!(
        fleet_server_key(server_addr)? == own,
        "{} is a Fleet bot of {own} and can only join that server",
        account.username
    );
    let store: SecretStore = store_file::load(&secrets_file(accounts_path))?;
    let raw = store.servers.get(own).with_context(|| {
        format!("no Fleet bot secret for {own}; import the server's pairing file again")
    })?;
    decode_secret(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manhattan::account_to_bot_identity;
    use manhattan_engine::BotIdentity;

    fn secret_of(acc: &Account, server: &str, accounts: &Path) -> Result<[u8; 32]> {
        match account_to_bot_identity(acc, server, accounts)? {
            BotIdentity::Fleet { secret, .. } => Ok(secret.0),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn import_binds_bots_to_their_server_and_keeps_the_secret_apart() {
        let dir = std::env::temp_dir().join(format!("mub-fleet-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (accounts, file) = (dir.join("accounts.json"), dir.join("pairing.json"));
        let pair = |byte: u8, bots: &str| {
            let secret = BASE64.encode([byte; 32]);
            std::fs::write(
                &file,
                format!(r#"{{"format":1,"secret":"{secret}","bots":[{bots}]}}"#),
            )
            .unwrap();
            secret
        };

        let first = pair(1, r#""+bot001","+bot002""#);
        let got = import_fleet_bots(&accounts, &file, "Play.Example.com").unwrap();
        assert_eq!((got.added, got.kept), (2, 0));
        assert!(!std::fs::read_to_string(&accounts).unwrap().contains(&first));
        let store = AccountStore::load(&accounts).unwrap();
        let bot = store.find_by_username("+bot001").unwrap().clone();
        assert!(bot.is_fleet_bot() && !bot.is_msa());
        let home = "play.example.com:25565";
        assert_eq!(secret_of(&bot, home, &accounts).unwrap(), [1; 32]);
        assert!(secret_of(&bot, "other.example.com", &accounts).is_err());
        assert!(secret_of(&bot, "play.example.com:25566", &accounts).is_err());

        // A replaced secret and roster: accounts keep their ids, nothing is deleted.
        pair(2, r#""+bot001","+bot003""#);
        let got = import_fleet_bots(&accounts, &file, home).unwrap();
        assert_eq!((got.added, got.kept), (1, 1));
        assert_eq!(got.unlisted, ["+bot002"]);
        assert_eq!(secret_of(&bot, home, &accounts).unwrap(), [2; 32]);
        let store = AccountStore::load(&accounts).unwrap();
        assert!(store.get(&bot.id).is_some() && store.accounts.len() == 3);

        // The same names on a second server are separate accounts.
        import_fleet_bots(&accounts, &file, "second.example.com").unwrap();
        assert_eq!(AccountStore::load(&accounts).unwrap().accounts.len(), 5);

        for bad in [r#""Notch""#, r#""+Bot""#, r#""+""#, ""] {
            pair(3, bad);
            assert!(import_fleet_bots(&accounts, &file, home).is_err(), "{bad}");
        }
        std::fs::write(&file, r#"{"format":1,"secret":"abc","bots":["+bot001"]}"#).unwrap();
        assert!(import_fleet_bots(&accounts, &file, home).is_err());
        assert_eq!(secret_of(&bot, home, &accounts).unwrap(), [2; 32]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
