//! Pure-Rust OpenSSH client (`ssh`, `ssh-keygen`) powered by `russh`.
//! Works natively on both iOS/iPadOS and Android without requiring external binaries.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use crate::rootfs::RootfsManager;
use anyhow::{bail, Context, Result};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::ssh_key::{private::Ed25519Keypair, LineEnding};
use russh::keys::{
    decode_secret_key, PrivateKey, PrivateKeyWithHashAlg, PublicKeyBase64, PublicKeyOrCertificate,
};
use russh::{Channel, ChannelMsg};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub const OPENSSH_VERSION: &str = "OpenSSH_9.9p2 Debian-1, russh 0.67 (MobileTerm)";

#[derive(Debug, Clone)]
pub struct SshSpec {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub identity_file: Option<String>,
    pub command: Option<String>,
    pub show_version: bool,
}

/// Parse OpenSSH-style `ssh` CLI arguments.
pub fn parse_ssh_args(args: &[String], default_user: &str) -> Result<SshSpec> {
    let mut user = default_user.to_string();
    let mut port = 22u16;
    let mut identity_file = None;
    let mut target: Option<String> = None;
    let mut cmd_parts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        if target.is_some() {
            cmd_parts.push(a.clone());
            i += 1;
            continue;
        }
        match a.as_str() {
            "-V" => {
                return Ok(SshSpec {
                    user,
                    host: String::new(),
                    port,
                    identity_file,
                    command: None,
                    show_version: true,
                });
            }
            "-p" => {
                i += 1;
                let p = args.get(i).context("ssh: option -p requires a port number")?;
                port = p.parse().with_context(|| format!("ssh: invalid port '{p}'"))?;
            }
            "-l" => {
                i += 1;
                user = args.get(i).context("ssh: option -l requires a username")?.clone();
            }
            "-i" => {
                i += 1;
                identity_file = Some(
                    args.get(i)
                        .context("ssh: option -i requires an identity file path")?
                        .clone(),
                );
            }
            // Ignoring these would connect differently from what was asked.
            "-F" | "-J" | "-L" | "-R" | "-D" => {
                bail!("ssh: option {a} is not supported by the built-in client; install Alpine for OpenSSH");
            }
            "-o" | "-c" | "-m" => {
                i += 1; // skip option value
            }
            s if s.starts_with('-') => {
                // Ignore common flags like -t, -T, -v, -A, -N, -q, -4, -6
            }
            other => {
                target = Some(other.to_string());
            }
        }
        i += 1;
    }

    let raw_target = target.context(
        "usage: ssh [-p port] [-i identity_file] [-l login_name] [user@]hostname [command]",
    )?;
    let host_part = if let Some((u, h)) = raw_target.split_once('@') {
        user = u.to_string();
        h
    } else {
        raw_target.as_str()
    };

    let host = if let Some((h, p)) = host_part.rsplit_once(':') {
        if let Ok(parsed) = p.parse::<u16>() {
            port = parsed;
            h.to_string()
        } else {
            host_part.to_string()
        }
    } else {
        host_part.to_string()
    };

    if host.is_empty() {
        bail!("ssh: missing hostname");
    }

    let command = if cmd_parts.is_empty() {
        None
    } else {
        Some(cmd_parts.join(" "))
    };

    Ok(SshSpec {
        user,
        host,
        port,
        identity_file,
        command,
        show_version: false,
    })
}

/// Generate an Ed25519 SSH keypair inside the rootfs (default `/root/.ssh/id_ed25519`).
pub fn run_ssh_keygen(rootfs: &RootfsManager, cwd: &Path, args: &[String]) -> Result<String> {
    let mut out_guest = PathBuf::from("/root/.ssh/id_ed25519");
    let mut comment = "root@alpine".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-f" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    out_guest = if p.starts_with('/') {
                        PathBuf::from(p)
                    } else {
                        cwd.join(p)
                    };
                }
            }
            "-C" => {
                i += 1;
                if let Some(c) = args.get(i) {
                    comment = c.clone();
                }
            }
            "-h" | "--help" => {
                return Ok(
                    "usage: ssh-keygen [-t ed25519] [-f output_keyfile] [-C comment]\r\n".into(),
                );
            }
            _ => {}
        }
        i += 1;
    }

    let priv_host = crate::vfs::host_path(rootfs.root(), "/", &out_guest.to_string_lossy());
    if let Some(parent) = priv_host.parent() {
        fs::create_dir_all(parent)?;
    }
    let pub_host = PathBuf::from(format!("{}.pub", priv_host.display()));

    let mut seed = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    let pem = key
        .to_openssh(LineEnding::LF)
        .map_err(|e| anyhow::anyhow!("OpenSSH key encoding failed: {e}"))?;
    let pub_line = format!(
        "{} {} {comment}\n",
        key.public_key().algorithm().as_str(),
        key.public_key().public_key_base64()
    );

    if priv_host.symlink_metadata().is_ok() || pub_host.symlink_metadata().is_ok() {
        bail!("ssh-keygen: {} already exists; remove it or choose another -f path", out_guest.display());
    }
    // Private from the moment it exists.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&priv_host)?
        .write_all(pem.as_bytes())?;
    fs::write(&pub_host, pub_line.as_bytes())?;

    let fp = key.fingerprint(russh::keys::HashAlg::Sha256);
    Ok(format!(
        "Generating public/private ed25519 key pair.\r\n\
         Your identification has been saved in {}\r\n\
         Your public key has been saved in {}.pub\r\n\
         The key fingerprint is:\r\n\
         {fp} {comment}\r\n",
        out_guest.display(),
        out_guest.display(),
    ))
}

struct ClientHandler {
    known_hosts_path: PathBuf,
    messages: mpsc::UnboundedSender<Vec<u8>>,
    host: String,
    port: u16,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Accept-new style: record host key into `/root/.ssh/known_hosts`.
        let (alg, b64) = match presented {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                (key.algorithm().as_str().to_string(), key.public_key_base64())
            }
            PublicKeyOrCertificate::Certificate(cert) => {
                let pk = russh::keys::PublicKey::from(cert.public_key().clone());
                (pk.algorithm().as_str().to_string(), pk.public_key_base64())
            }
        };
        let host_entry = if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        };
        let existing = fs::read_to_string(&self.known_hosts_path).unwrap_or_default();
        match check_known_hosts(&existing, &host_entry, &b64) {
            HostKey::Known => Ok(true),
            // First contact: remember the key.
            HostKey::New => {
                if let Some(p) = self.known_hosts_path.parent() {
                    let _ = fs::create_dir_all(p);
                }
                let separator = if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" };
                let next = format!("{existing}{separator}{host_entry} {alg} {b64}\n");
                let _ = fs::write(&self.known_hosts_path, next);
                Ok(true)
            }
            HostKey::Changed => {
                let _ = self.messages.send(
                    format!(
                        "\x1b[1;31mWARNING: the host key of {host_entry} has changed!\x1b[0m\r\n\
                         Someone may be intercepting the connection. If the change is expected,\r\n\
                         remove the old line from /root/.ssh/known_hosts and try again.\r\n"
                    )
                    .into_bytes(),
                );
                Ok(false)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HostKey {
    Known,
    New,
    Changed,
}

fn check_known_hosts(known_hosts: &str, host: &str, key: &str) -> HostKey {
    let mut result = HostKey::New;
    for line in known_hosts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hosts), Some(_algorithm), Some(recorded)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if !hosts.split(',').any(|h| h == host) {
            continue;
        }
        if recorded == key {
            return HostKey::Known;
        }
        result = HostKey::Changed;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_host_key_is_rejected() {
        let known = "example.com,10.0.0.1 ssh-ed25519 AAAA\n";
        assert_eq!(check_known_hosts(known, "example.com", "AAAA"), HostKey::Known);
        assert_eq!(check_known_hosts(known, "10.0.0.1", "BBBB"), HostKey::Changed);
        assert_eq!(check_known_hosts(known, "other.org", "AAAA"), HostKey::New);
    }
}

pub enum SshInput {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16, width: u32, height: u32 },
    Close,
}

/// Run an interactive SSH session, streaming terminal output via `out_tx` and reading
/// user input/resizes from `in_rx`.
pub async fn run_interactive_ssh(
    rootfs: RootfsManager,
    spec: SshSpec,
    cols: u16,
    rows: u16,
    width: u32,
    height: u32,
    mut in_rx: mpsc::UnboundedReceiver<SshInput>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
) -> Result<()> {
    let send_str = |s: &str| {
        let _ = out_tx.send(s.as_bytes().to_vec());
    };

    send_str(&format!("Connecting to {}@{}:{}...\r\n", spec.user, spec.host, spec.port));

    let stream = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        TcpStream::connect((spec.host.as_str(), spec.port)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("ssh: connect to host {} port {}: Connection timed out", spec.host, spec.port))?
    .with_context(|| format!("ssh: connect to host {} port {}", spec.host, spec.port))?;
    let _ = stream.set_nodelay(true);

    let mut config = client::Config::default();
    config.nodelay = true;
    config.keepalive_interval = Some(std::time::Duration::from_secs(30));
    let handler = ClientHandler {
        known_hosts_path: crate::vfs::host_path(rootfs.root(), "/", "/root/.ssh/known_hosts"),
        messages: out_tx.clone(),
        host: spec.host.clone(),
        port: spec.port,
    };

    let mut session = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        client::connect_stream(Arc::new(config), stream, handler),
    )
    .await
    .map_err(|_| anyhow::anyhow!("ssh: handshake timed out"))??;

    // 1. Try public-key authentication first if a key exists.
    let mut authed = false;
    let key_candidates: Vec<PathBuf> = if let Some(ref p) = spec.identity_file {
        vec![crate::vfs::host_path(rootfs.root(), "/root", p)]
    } else {
        vec![
            rootfs.root().join("root/.ssh/id_ed25519"),
            rootfs.root().join("root/.ssh/id_rsa"),
        ]
    };

    for key_path in key_candidates {
        if let Ok(pem) = fs::read_to_string(&key_path) {
            if let Ok(key) = decode_secret_key(&pem, None) {
                let hash = session.best_supported_rsa_hash().await?.flatten();
                let priv_key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                if session.authenticate_publickey(&spec.user, priv_key).await?.success() {
                    authed = true;
                    break;
                }
            }
        }
    }

    // 2. Prompt interactively for password (up to 3 attempts) if public-key auth didn't succeed.
    if !authed {
        for _ in 0..3 {
            send_str(&format!("{}@{}'s password: ", spec.user, spec.host));
            let Some(password) = read_password(&mut in_rx).await else {
                send_str("\r\n");
                let _ = session.disconnect(russh::Disconnect::ByApplication, "cancelled", "en").await;
                return Ok(());
            };
            send_str("\r\n");

            if matches!(session.authenticate_password(&spec.user, &password).await?, AuthResult::Success) {
                authed = true;
                break;
            }
            // Fallback to keyboard-interactive (common on PAM/Linux servers)
            if let Ok(mut reply) = session.authenticate_keyboard_interactive_start(&spec.user, None::<String>).await {
                for _ in 0..3 {
                    match reply {
                        KeyboardInteractiveAuthResponse::Success => {
                            authed = true;
                            break;
                        }
                        KeyboardInteractiveAuthResponse::Failure { .. } => break,
                        KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                            let answers = prompts.iter().map(|_| password.clone()).collect();
                            match session.authenticate_keyboard_interactive_respond(answers).await {
                                Ok(next) => reply = next,
                                Err(_) => break,
                            }
                        }
                    }
                }
                if authed {
                    break;
                }
            }
            send_str("Permission denied, please try again.\r\n");
        }
    }

    if !authed {
        let _ = session.disconnect(russh::Disconnect::ByApplication, "auth failed", "en").await;
        bail!("{}@{}: Permission denied (publickey,password).", spec.user, spec.host);
    }

    let mut channel: Channel<client::Msg> = session.channel_open_session().await?;
    channel
        .request_pty(true, "xterm-256color", cols.into(), rows.into(), width, height, &[])
        .await?;
    match &spec.command {
        Some(cmd) => channel.exec(true, cmd.as_str()).await?,
        None => channel.request_shell(true).await?,
    }

    loop {
        tokio::select! {
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if out_tx.send(data.to_vec()).is_err() {
                            break;
                        }
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
            ev = in_rx.recv() => {
                match ev {
                    Some(SshInput::Data(bytes)) => {
                        if channel.data(&bytes[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(SshInput::Resize { cols, rows, width, height }) => {
                        let _ = channel.window_change(cols.into(), rows.into(), width, height).await;
                    }
                    Some(SshInput::Close) | None => break,
                }
            }
        }
    }

    let _ = session.disconnect(russh::Disconnect::ByApplication, "closed", "en").await;
    send_str(&format!("\r\nConnection to {} closed.\r\n", spec.host));
    Ok(())
}

async fn read_password(in_rx: &mut mpsc::UnboundedReceiver<SshInput>) -> Option<String> {
    let mut pw = String::new();
    while let Some(ev) = in_rx.recv().await {
        match ev {
            SshInput::Close => return None,
            SshInput::Resize { .. } => {}
            SshInput::Data(bytes) => {
                for b in bytes {
                    match b {
                        0x03 | 0x04 => return None, // Ctrl+C / Ctrl+D
                        b'\r' | b'\n' => return Some(pw),
                        0x08 | 0x7f => {
                            pw.pop();
                        }
                        0x20..=0x7e => pw.push(b as char),
                        _ => {}
                    }
                }
            }
        }
    }
    None
}
