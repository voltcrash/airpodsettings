//! `airpodsd <command> ...`: send one command to the running daemon.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};

use crate::util;

/// What the client prints for a reply, and its exit code.
pub fn render(reply: &Value) -> (Result<String, String>, i32) {
    if reply.get("ok") != Some(&Value::Bool(true)) {
        let msg = reply.get("error").and_then(Value::as_str).unwrap_or("failed");
        return (Err(msg.to_string()), 1);
    }
    let pretty = |v: &Value| serde_json::to_string_pretty(v).expect("JSON");
    let out = if let Some(state) = reply.get("state") {
        Some(pretty(state))
    } else if let Some(audio) = reply.get("audio") {
        Some(pretty(audio))
    } else if let Some(settings) = reply.get("settings") {
        Some(pretty(settings))
    } else {
        reply.get("mode").map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_string))
    };
    (Ok(out.unwrap_or_default()), 0)
}

pub fn client(cmd: &str, args: &[String]) -> i32 {
    let exchange = || -> std::io::Result<Vec<u8>> {
        let mut c = UnixStream::connect(util::socket_path())?;
        c.set_read_timeout(Some(Duration::from_secs(8)))?;
        c.set_write_timeout(Some(Duration::from_secs(8)))?;
        let mut req = serde_json::to_string(&json!({"cmd": cmd, "args": args})).expect("JSON");
        req.push('\n');
        c.write_all(req.as_bytes())?;
        let mut buf = Vec::new();
        BufReader::new(&c).read_until(b'\n', &mut buf)?;
        Ok(buf)
    };
    let buf = match exchange() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("airpodsd is not running ({})", util::strerror(&e));
            return 2;
        }
    };
    let Ok(reply) = serde_json::from_slice::<Value>(&buf) else {
        eprintln!("bad reply from airpodsd");
        return 1;
    };
    match render(&reply) {
        (Ok(text), code) => {
            if !text.is_empty() {
                println!("{text}");
            }
            code
        }
        (Err(msg), code) => {
            eprintln!("{msg}");
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_like_the_python_client() {
        assert_eq!(render(&json!({"ok": true, "mode": "anc", "changed": true})), (Ok("anc".into()), 0));
        assert_eq!(render(&json!({"ok": true, "changed": true})), (Ok(String::new()), 0));
        assert_eq!(
            render(&json!({"ok": false, "error": "No AirPods connected"})),
            (Err("No AirPods connected".into()), 1)
        );
        assert_eq!(render(&json!({"ok": false})), (Err("failed".into()), 1));
        assert_eq!(
            render(&json!({"ok": true, "audio": {"codec": "aac", "recording": [], "x": {}}, "changed": false})),
            (Ok("{\n  \"codec\": \"aac\",\n  \"recording\": [],\n  \"x\": {}\n}".into()), 0)
        );
        assert_eq!(
            render(&json!({"ok": true, "state": {"name": "Lakshmi’s"}})),
            (Ok("{\n  \"name\": \"Lakshmi’s\"\n}".into()), 0)
        );
    }
}
