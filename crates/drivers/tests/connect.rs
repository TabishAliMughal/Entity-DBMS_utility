//! The connection layer: profiles, the SSH tunnel against an in-process SSH server, the store and,
//! when `SQV_PG_TLS` or `SQV_MYSQL_TLS` is set (see docs/LOCAL_SETUP.md), TLS against real servers.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{count, scratch};
use dbms_core::*;
use dbms_drivers::{Secrets, Tunnel, connect, store::Store, trust_host_key};
use russh::Channel;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Jump;

impl server::Handler for Jump {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if (user, password) == ("jump", "right") { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut target = TcpStream::connect((host, u16::try_from(port).unwrap())).await?;
        reply.accept().await;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut target).await;
        });
        Ok(())
    }
}

/// An SSH server on a free port that accepts `jump` / `right` and forwards TCP.
async fn ssh_server() -> u16 {
    ssh_server_on(0).await
}

async fn ssh_server_on(port: u16) -> u16 {
    let key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap();
    let mut config = server::Config::default();
    config.keys = vec![key];
    config.auth_rejection_time = std::time::Duration::ZERO;
    let config = Arc::new(config);
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, socket, Jump).await {
                    let _ = session.await;
                }
            });
        }
    });
    port
}

/// A jump host for trying the tunnel in the running app: `jump` / `right` on 127.0.0.1:22222.
#[tokio::test]
#[ignore = "serves for ten minutes"]
async fn serve_ssh() {
    ssh_server_on(22222).await;
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
}

fn jump(port: u16) -> SshTunnel {
    SshTunnel { host: "127.0.0.1".into(), port, user: "jump".into(), key_file: None }
}

/// Opens a tunnel, accepting the server's key on first sight as the user would.
async fn open_trusting(ssh: &SshTunnel, known_hosts: &Path, host: &str, port: u16) -> Result<Tunnel> {
    let wait = std::time::Duration::from_secs(20);
    match Tunnel::open(ssh, Some("right"), known_hosts, host, port, wait).await {
        Err(DbError::UnknownHostKey { host: h, port: p, key, fingerprint }) => {
            assert!(fingerprint.starts_with("SHA256:"));
            trust_host_key(known_hosts, &h, p, &key)?;
            Tunnel::open(ssh, Some("right"), known_hosts, host, port, wait).await
        }
        other => other,
    }
}

#[tokio::test]
async fn tunnel_forwards_and_checks_keys_and_passwords() {
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = echo.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    let known_hosts = scratch("known_hosts");
    let ssh = jump(ssh_server().await);
    let wait = std::time::Duration::from_secs(20);

    let first = Tunnel::open(&ssh, Some("right"), &known_hosts, "127.0.0.1", echo_port, wait).await;
    assert!(matches!(first, Err(DbError::UnknownHostKey { .. })), "nothing is trusted on first sight");
    let tunnel = open_trusting(&ssh, &known_hosts, "127.0.0.1", echo_port).await.unwrap();
    for _ in 0..2 {
        let mut socket = TcpStream::connect(("127.0.0.1", tunnel.local_port)).await.unwrap();
        socket.write_all(b"ping").await.unwrap();
        let mut answer = [0; 4];
        socket.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"ping");
    }

    let wrong = Tunnel::open(&ssh, Some("wrong"), &known_hosts, "127.0.0.1", echo_port, wait).await;
    assert!(matches!(wrong, Err(DbError::Auth(_))), "{:?}", wrong.err());

    // Another server behind the same address has another key: refused, not offered for trust.
    let impostor = ssh_server().await;
    let old =
        std::fs::read_to_string(&known_hosts).unwrap().replace(&format!(":{}", ssh.port), &format!(":{impostor}"));
    std::fs::write(&known_hosts, old).unwrap();
    let changed = Tunnel::open(&jump(impostor), Some("right"), &known_hosts, "127.0.0.1", echo_port, wait).await;
    assert!(matches!(changed, Err(DbError::Connect(_))), "{:?}", changed.err());
}

fn profile(engine: Engine, target: Target) -> ConnectionProfile {
    ConnectionProfile {
        id: "test".into(),
        name: "test".into(),
        engine,
        group: None,
        color: None,
        read_only: false,
        production: false,
        timeout_secs: 20,
        target,
    }
}

#[tokio::test]
async fn files_and_errors_through_a_profile() {
    let path = scratch("profile.db");
    std::fs::write(&path, b"").unwrap();
    let mut file = profile(Engine::Sqlite, Target::File { path });
    let secrets = Secrets::default();
    let known_hosts = PathBuf::from("unused");
    let connection = connect(&file, &secrets, &known_hosts).await.unwrap();
    connection.driver.execute("CREATE TABLE t (a)").await.unwrap();
    drop(connection);
    file.read_only = true;
    let connection = connect(&file, &secrets, &known_hosts).await.unwrap();
    assert!(connection.driver.execute("DROP TABLE t").await.is_err());

    let nowhere = HostTarget { host: "127.0.0.1".into(), port: 1, tls: TlsMode::Disable, ..Default::default() };
    for engine in [Engine::PostgreSql, Engine::MySql] {
        let outcome = connect(&profile(engine, Target::Host(nowhere.clone())), &secrets, &known_hosts).await;
        assert!(matches!(outcome.err(), Some(DbError::Connect(_) | DbError::Timeout(_))), "{engine:?}");
    }
    let tunnelled = HostTarget { tls: TlsMode::VerifyFull, ssh: Some(jump(22)), ..nowhere };
    let outcome = connect(&profile(Engine::PostgreSql, Target::Host(tunnelled)), &secrets, &known_hosts).await;
    assert!(matches!(outcome.err(), Some(DbError::Tls(_))));
}

/// `host,port,user,password,database[,ca file]`.
async fn server_over_tls_and_tunnel(engine: Engine, variable: &str, encrypted: &str) {
    let Ok(spec) = std::env::var(variable) else {
        eprintln!("skipped: {variable} is not set");
        return;
    };
    let parts: Vec<&str> = spec.split(',').collect();
    let mut target = HostTarget {
        host: parts[0].into(),
        port: parts[1].parse().unwrap(),
        user: parts[2].into(),
        database: Some(parts[4].into()),
        tls: TlsMode::Require,
        ca_file: parts.get(5).map(PathBuf::from),
        ..Default::default()
    };
    let secrets = Secrets { password: Some(parts[3].into()), ssh: Some("right".into()) };
    let known_hosts = scratch(&format!("{variable}-known_hosts"));

    let direct = profile(engine, Target::Host(target.clone()));
    let connection = connect(&direct, &secrets, &known_hosts).await.unwrap();
    assert_eq!(count(&*connection.driver, encrypted).await, 1, "the session is encrypted");

    if target.ca_file.is_some() {
        target.tls = TlsMode::VerifyFull;
        connect(&profile(engine, Target::Host(target.clone())), &secrets, &known_hosts).await.unwrap();
        // Signed by a CA the profile does not name.
        target.ca_file = None;
        let outcome = connect(&profile(engine, Target::Host(target.clone())), &secrets, &known_hosts).await;
        let error = outcome.err();
        assert!(matches!(error, Some(DbError::Tls(_))), "{error:?}");
        target.ca_file = parts.get(5).map(PathBuf::from);
        target.tls = TlsMode::VerifyCa;
    }

    let wrong = Secrets { password: Some("wrong".into()), ssh: None };
    let outcome = connect(&profile(engine, Target::Host(target.clone())), &wrong, &known_hosts).await;
    assert!(matches!(outcome.err(), Some(DbError::Auth(_))));

    let ssh = jump(ssh_server().await);
    drop(open_trusting(&ssh, &known_hosts, &target.host, target.port).await.unwrap());
    target.ssh = Some(ssh);
    let connection = connect(&profile(engine, Target::Host(target.clone())), &secrets, &known_hosts).await.unwrap();
    assert_eq!(count(&*connection.driver, encrypted).await, 1);
    assert!(!connection.driver.catalog(&Scope::default()).await.unwrap().schemas.is_empty());

    // A pooled connection the server has killed is replaced.
    let other = connect(&profile(engine, Target::Host(target)), &secrets, &known_hosts).await.unwrap();
    let db = &*connection.driver;
    if engine == Engine::SqlServer {
        // Only `ping` and the catalog reuse connections here, so every other session is ended.
        db.ping().await.unwrap();
        let kill = "DECLARE @k nvarchar(max) = ''; SELECT @k += 'KILL ' + CAST(session_id AS varchar(9)) + ';' \
                    FROM sys.dm_exec_sessions WHERE is_user_process = 1 AND session_id <> @@SPID \
                    AND database_id = DB_ID(); EXEC(@k)";
        other.driver.execute(kill).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        db.ping().await.unwrap();
        return;
    }
    let (who, kill) = match engine {
        Engine::PostgreSql => ("SELECT pg_backend_pid()::bigint", "SELECT pg_terminate_backend({})"),
        _ => ("SELECT CAST(CONNECTION_ID() AS SIGNED)", "KILL {}"),
    };
    let id = count(db, who).await;
    other.driver.execute(&kill.replace("{}", &id.to_string())).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_ne!(count(db, who).await, id);
}

#[tokio::test]
async fn postgres_tls_and_tunnel() {
    let encrypted = "SELECT count(*) FROM pg_stat_ssl WHERE pid = pg_backend_pid() AND ssl";
    server_over_tls_and_tunnel(Engine::PostgreSql, "SQV_PG_TLS", encrypted).await;
}

#[tokio::test]
async fn mysql_tls_and_tunnel() {
    let encrypted = "SELECT COUNT(*) FROM performance_schema.session_status \
                     WHERE VARIABLE_NAME = 'Ssl_cipher' AND VARIABLE_VALUE <> ''";
    server_over_tls_and_tunnel(Engine::MySql, "SQV_MYSQL_TLS", encrypted).await;
}

#[test]
fn store_round_trips_and_keeps_secrets_out() {
    let file = scratch("connections.toml");
    assert_eq!(Store::load(&file).unwrap(), Store::default());
    let mut store = Store::default();
    store.connections.push(profile(Engine::Sqlite, Target::File { path: "a.db".into() }));
    for name in ["a.db", "b.db", "a.db"] {
        store.add_recent_file(Path::new(name));
    }
    store.save(&file).unwrap();
    assert_eq!(Store::load(&file).unwrap(), store);
    assert_eq!(store.recent_files, [PathBuf::from("a.db"), PathBuf::from("b.db")]);

    let leak = Target::Odbc { connection_string: "DSN=x;PWD=secret".into() };
    store.connections.push(profile(Engine::Odbc, leak));
    assert!(store.save(&file).is_err());
    assert!(!std::fs::read_to_string(&file).unwrap().contains("secret"));

    std::fs::write(&file, "not toml [").unwrap();
    assert!(Store::load(&file).is_err());
}

/// Writes to the real Windows Credential Manager and removes the entry again.
#[test]
#[cfg_attr(not(windows), ignore = "needs the Windows Credential Manager")]
fn secrets_round_trip_through_the_credential_manager() {
    use dbms_drivers::store::{load_secrets, save_secrets};
    let id = format!("sqv-test-{}", std::process::id());
    save_secrets(&id, &Secrets { password: Some("p@ss".into()), ssh: None }).unwrap();
    let loaded = load_secrets(&id);
    save_secrets(&id, &Secrets::default()).unwrap();
    let loaded = loaded.unwrap();
    assert_eq!((loaded.password.as_deref(), loaded.ssh), (Some("p@ss"), None));
    assert!(load_secrets(&id).unwrap().password.is_none(), "removed");
}

#[tokio::test]
async fn mssql_tls_and_tunnel() {
    let encrypted =
        "SELECT COUNT(*) FROM sys.dm_exec_connections WHERE session_id = @@SPID AND encrypt_option = 'TRUE'";
    server_over_tls_and_tunnel(Engine::SqlServer, "SQV_MSSQL_TLS", encrypted).await;
}
