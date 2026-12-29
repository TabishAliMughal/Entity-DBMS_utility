//! SSH local port forward, the same as `ssh -L`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use dbms_core::{DbError, Result, SshTunnel};
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The forward lives as long as this value.
pub struct Tunnel {
    pub local_port: u16,
    task: JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct Settings {
    ssh: SshTunnel,
    /// Password, or passphrase of the key file.
    secret: Option<String>,
    known_hosts: PathBuf,
    timeout: Duration,
}

struct HostCheck {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    rejected: Arc<Mutex<Option<DbError>>>,
}

impl client::Handler for HostCheck {
    type Error = russh::Error;

    async fn check_server_key(&mut self, offered: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = offered else { return Ok(false) };
        let own = russh::keys::check_known_hosts_path(&self.host, self.port, key, &self.known_hosts);
        // The user's OpenSSH file counts too. A changed key in either is refused.
        let trusted = match own {
            Ok(false) => russh::keys::check_known_hosts(&self.host, self.port, key),
            other => other,
        };
        let problem = match trusted {
            Ok(true) => return Ok(true),
            Ok(false) => DbError::UnknownHostKey {
                host: self.host.clone(),
                port: self.port,
                fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
                key: key.to_openssh().unwrap_or_default(),
            },
            Err(e) => DbError::Connect(format!("SSH host key of {} is not the one seen before: {e}", self.host)),
        };
        *self.rejected.lock().unwrap_or_else(PoisonError::into_inner) = Some(problem);
        Ok(false)
    }
}

/// Records a host key the user accepted (`key` in OpenSSH format).
pub fn trust_host_key(known_hosts: &Path, host: &str, port: u16, key: &str) -> Result<()> {
    let other = |e: &dyn std::fmt::Display| DbError::Other(format!("cannot save the host key: {e}"));
    let key = PublicKey::from_openssh(key).map_err(|e| other(&e))?;
    russh::keys::known_hosts::learn_known_hosts_path(host, port, &key, known_hosts).map_err(|e| other(&e))
}

async fn session(settings: &Settings) -> Result<Handle<HostCheck>> {
    let ssh = &settings.ssh;
    let rejected = Arc::new(Mutex::new(None));
    let check = HostCheck {
        host: ssh.host.clone(),
        port: ssh.port,
        known_hosts: settings.known_hosts.clone(),
        rejected: rejected.clone(),
    };
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(30));
    let config = Arc::new(config);
    let fail = |e: russh::Error| DbError::Connect(format!("SSH {}:{}: {e}", ssh.host, ssh.port));
    let work = async {
        let mut handle = match client::connect(config, (ssh.host.as_str(), ssh.port), check).await {
            Ok(handle) => handle,
            Err(e) => {
                let problem = rejected.lock().unwrap_or_else(PoisonError::into_inner).take();
                return Err(problem.unwrap_or_else(|| fail(e)));
            }
        };
        let accepted = if let Some(file) = &ssh.key_file {
            let key = russh::keys::load_secret_key(file, settings.secret.as_deref())
                .map_err(|e| DbError::Auth(format!("cannot read the SSH key {}: {e}", file.display())))?;
            let hash = handle.best_supported_rsa_hash().await.map_err(fail)?.flatten();
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            handle.authenticate_publickey(&ssh.user, key).await.map_err(fail)?
        } else {
            let password = settings.secret.clone().unwrap_or_default();
            handle.authenticate_password(&ssh.user, password).await.map_err(fail)?
        };
        if !accepted.success() {
            return Err(DbError::Auth(format!("SSH server {} refused user {}", ssh.host, ssh.user)));
        }
        Ok(handle)
    };
    tokio::time::timeout(settings.timeout, work)
        .await
        .map_err(|_| DbError::Timeout(format!("SSH server {}:{} did not answer", ssh.host, ssh.port)))?
}

impl Tunnel {
    /// Forwards a free port on 127.0.0.1 to `host:port` as seen from the SSH server.
    pub async fn open(
        ssh: &SshTunnel,
        secret: Option<&str>,
        known_hosts: &Path,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<Self> {
        let settings = Settings {
            ssh: ssh.clone(),
            secret: secret.map(str::to_owned),
            known_hosts: known_hosts.to_owned(),
            timeout,
        };
        // Connect now so that SSH problems are reported as such.
        let mut current = Arc::new(session(&settings).await?);
        let io = |e: std::io::Error| DbError::Connect(format!("cannot open a local port: {e}"));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(io)?;
        let local_port = listener.local_addr().map_err(io)?.port();
        let host = host.to_owned();
        let task = tokio::spawn(async move {
            // Aborting this task drops the set, which closes every forwarded connection.
            let mut forwards = tokio::task::JoinSet::new();
            loop {
                let Ok((socket, _)) = listener.accept().await else { break };
                while forwards.try_join_next().is_some() {}
                if current.is_closed() {
                    // Failing closes the socket, which the database client reports; the next try reconnects.
                    let Ok(fresh) = session(&settings).await else { continue };
                    current = Arc::new(fresh);
                }
                forwards.spawn(forward(current.clone(), socket, host.clone(), port));
            }
        });
        Ok(Self { local_port, task })
    }
}

async fn forward(session: Arc<Handle<HostCheck>>, mut socket: TcpStream, host: String, port: u16) {
    let Ok(channel) = session.channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0).await else { return };
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
}
