//! D1 and Snowflake have no local server and no test account, so their protocol handling runs
//! against canned answers. This is not a test of the real services.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{all, drain};
use dbms_core::*;
use dbms_drivers::{SnowflakeAuth, SnowflakeDriver, SnowflakeOptions, SqliteHttpDriver};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Log = Arc<Mutex<Vec<String>>>;

/// Answers every request with `reply(request line, body)`; returns the address and what was asked.
async fn serve(reply: fn(&str, &str) -> (u16, String)) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let seen = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let n = stream.read(&mut buffer).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok())
                        .unwrap_or(0);
                    if body.len() < length {
                        continue;
                    }
                    let line = head.lines().next().unwrap_or_default();
                    seen.lock().unwrap().push(format!("{line} {body}"));
                    let (status, answer) = reply(line, body);
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    return;
                }
            });
        }
    });
    (url, log)
}

fn d1(_: &str, body: &str) -> (u16, String) {
    if body.contains("SELEC ") {
        return (400, r#"{"success":false,"errors":[{"message":"near \"SELEC\": syntax error"}]}"#.into());
    }
    let answer = r#"{"success":true,"result":[{"results":{"columns":["a","b"],"rows":[[1,"x"],[2,null],[3,[0,255]]]},
        "meta":{"changes":0}}]}"#;
    (200, answer.into())
}

#[tokio::test]
async fn d1_protocol() {
    let (url, log) = serve(d1).await;
    let db = SqliteHttpDriver::d1(&url, "acc", "db-1", Some("t".into()), false, Duration::from_secs(10)).await.unwrap();
    assert_eq!(all(&db, "SELECT a, b FROM t").await[2], [Value::Int(3), Value::Bytes(vec![0, 255])]);
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));
    assert!(log.lock().unwrap()[0].starts_with("POST /accounts/acc/d1/database/db-1/raw "));
    let rebuild = db.apply(&["BEGIN".into(), "DROP TABLE t".into()]).await;
    assert!(matches!(rebuild, Err(DbError::Unsupported(_))), "{rebuild:?}");
    db.execute_bound("UPDATE t SET b = ? WHERE a = ?", &[Value::Text("x'".into()), Value::Int(1)]).await.unwrap();
    assert!(log.lock().unwrap().last().unwrap().contains(r#""params":["x'","1"]"#));
    let bad = SqliteHttpDriver::d1(&url, "../x", "db", None, false, Duration::from_secs(10)).await;
    assert!(bad.is_err(), "an id cannot change the address");
}

fn snowflake(line: &str, body: &str) -> (u16, String) {
    let submit = line.starts_with("POST /api/v2/statements?async=true");
    if submit && body.contains("SELEC ") {
        return (422, r#"{"message":"SQL compilation error: syntax error line 1","sqlState":"42000"}"#.into());
    }
    if submit {
        let handle = if body.contains("endless") { "slow" } else { "h1" };
        return (202, format!(r#"{{"statementHandle":"{handle}"}}"#));
    }
    if line.contains("/slow") {
        return (202, r#"{"statementHandle":"slow"}"#.into());
    }
    if line.contains("partition=1") {
        return (200, r#"{"data":[["3","c"]]}"#.into());
    }
    let answer = r#"{"resultSetMetaData":{"rowType":[{"name":"A","type":"fixed","scale":0},{"name":"B","type":"text"}],
        "partitionInfo":[{},{}]},"data":[["1","a"],["2",null]]}"#;
    (200, answer.into())
}

#[tokio::test]
async fn snowflake_protocol() {
    let (url, log) = serve(snowflake).await;
    let options = SnowflakeOptions { url, warehouse: Some("wh".into()), ..Default::default() };
    let auth = SnowflakeAuth::Token("t".into());
    let db = SnowflakeDriver::connect(options, auth, false, Duration::from_secs(10)).await.unwrap();
    let rows = all(&db, "SELECT * FROM t").await;
    assert_eq!(rows.len(), 3, "both partitions");
    assert_eq!(rows[2], [Value::Int(3), Value::Text("c".into())]);
    assert_eq!(rows[1][1], Value::Null);
    assert!(log.lock().unwrap().iter().any(|l| l.contains(r#""warehouse":"wh""#)));
    assert!(matches!(db.execute("SELEC 1").await, Err(DbError::Syntax { .. })));

    db.execute_bound("UPDATE t SET b = ? WHERE a = ?", &[Value::Text("x'".into()), Value::Int(1)]).await.unwrap();
    let sent = r#""bindings":{"1":{"type":"TEXT","value":"x'"},"2":{"type":"FIXED","value":"1"}}"#;
    assert!(log.lock().unwrap().iter().any(|l| l.contains(sent)), "{:?}", log.lock().unwrap());

    let opts = QueryOpts::default();
    let token = opts.cancel.clone();
    let work = async {
        match db.query("endless", opts).await {
            Ok(result) => drain(result).await.map(drop),
            Err(e) => Err(e),
        }
    };
    let stop = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        db.cancel(&token).await.unwrap();
    };
    let (done, ()) = tokio::join!(work, stop);
    assert!(matches!(done, Err(DbError::Cancelled)), "{done:?}");
    assert!(log.lock().unwrap().iter().any(|l| l.starts_with("POST /api/v2/statements/slow/cancel")));
}
