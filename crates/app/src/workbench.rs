//! Reads MySQL Workbench's `connections.xml`. Passwords are not in it and are not looked for.

use std::path::PathBuf;

use dbms_core::{ConnectionProfile, Engine, HostTarget, SshTunnel, Target, TlsMode};

/// Where Workbench keeps its connections.
pub fn file() -> PathBuf {
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    appdata.join("MySQL").join("Workbench").join("connections.xml")
}

pub fn parse(xml: &str) -> Result<Vec<ConnectionProfile>, String> {
    let document = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let connections = document
        .descendants()
        .filter(|n| n.attribute("struct-name") == Some("db.mgmt.Connection") && n.attribute("type") == Some("object"));
    let mut found = Vec::new();
    for connection in connections {
        let child = |key: &str| connection.children().find(|c| c.attribute("key") == Some(key));
        let parameters = child("parameterValues");
        let value = |key: &str| {
            let node = parameters?.children().find(|c| c.attribute("key") == Some(key))?;
            node.text().map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned)
        };
        let Some(host) = value("hostName") else { continue };
        let tunnelled = child("driver").and_then(|d| d.text()).is_some_and(|d| d.to_ascii_lowercase().contains("ssh"));
        let ssh = value("sshHost").filter(|_| tunnelled).map(|address| {
            let (ssh_host, port) = address.rsplit_once(':').unwrap_or((&address, "22"));
            SshTunnel {
                host: ssh_host.to_owned(),
                port: port.parse().unwrap_or(22),
                user: value("sshUserName").unwrap_or_default(),
                key_file: value("sshKeyFile").map(Into::into),
            }
        });
        // useSSL: 0 no, 1 if available, 2 require, 3 verify CA, 4 verify identity.
        let tls = match value("useSSL").as_deref() {
            Some("0") => TlsMode::Disable,
            Some("2") => TlsMode::Require,
            Some("3") => TlsMode::VerifyCa,
            Some("4") if ssh.is_none() => TlsMode::VerifyFull,
            Some("4") => TlsMode::VerifyCa,
            _ => TlsMode::Prefer,
        };
        let id = connection.attribute("id").unwrap_or(&host).to_ascii_lowercase();
        found.push(ConnectionProfile {
            // Stable, so that importing again updates instead of duplicating.
            id: format!("wb{}", id.chars().filter(char::is_ascii_alphanumeric).collect::<String>()),
            name: child("name").and_then(|n| n.text()).unwrap_or(&host).to_owned(),
            engine: Engine::MySql,
            group: Some("MySQL Workbench".into()),
            color: None,
            read_only: false,
            production: false,
            timeout_secs: 15,
            target: Target::Host(HostTarget {
                port: value("port").and_then(|p| p.parse().ok()).unwrap_or(3306),
                user: value("userName").unwrap_or_default(),
                database: value("schema"),
                tls,
                ca_file: value("sslCA").map(Into::into),
                client_cert_file: value("sslCert").map(Into::into),
                client_key_file: value("sslKey").map(Into::into),
                ssh,
                host,
                instance: None,
            }),
        });
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI exports a `test` macro that would replace the built-in one.
    use dbms_core::{Target, TlsMode};

    use super::parse;

    #[test]
    fn hosts_tunnels_and_tls_are_read() {
        let xml = r#"<?xml version="1.0"?><data grt_format="2.0"><value type="list" content-struct-name="db.mgmt.Connection">
          <value type="object" struct-name="db.mgmt.Connection" id="{AB-1}">
            <link type="object" key="driver">com.mysql.rdbms.mysql.driver.native_sshtun</link>
            <value type="dict" key="parameterValues">
              <value type="string" key="hostName">db.internal</value>
              <value type="int" key="port">3307</value>
              <value type="string" key="userName">app</value>
              <value type="string" key="schema"></value>
              <value type="int" key="useSSL">4</value>
              <value type="string" key="sshHost">jump.example:2222</value>
              <value type="string" key="sshUserName">deploy</value>
            </value>
            <value type="string" key="name">Staging</value>
          </value>
        </value></data>"#;
        let found = parse(xml).unwrap();
        assert_eq!((found.len(), found[0].name.as_str(), found[0].id.as_str()), (1, "Staging", "wbab1"));
        let Target::Host(host) = &found[0].target else { panic!("not a host") };
        assert_eq!((host.host.as_str(), host.port, host.database.as_deref()), ("db.internal", 3307, None));
        assert_eq!(host.tls, TlsMode::VerifyCa);
        let ssh = host.ssh.as_ref().unwrap();
        assert_eq!((ssh.host.as_str(), ssh.port, ssh.user.as_str()), ("jump.example", 2222, "deploy"));
        assert!(parse("<data").is_err());
    }
}
