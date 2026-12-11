//! The adb server's own protocol, on the port it listens on: what `adb -s <serial> exec-out` does, without
//! a process for each command, and with a command's input open.

use std::io::ErrorKind;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::phone::{Result, note_failure};

const SHELL_WAIT: Duration = Duration::from_secs(30);

async fn service(stream: &mut TcpStream, name: &str) -> Result<()> {
    let failed = |e: std::io::Error| {
        note_failure();
        format!("adb stopped answering: {e}")
    };
    stream.write_all(format!("{:04x}{name}", name.len()).as_bytes()).await.map_err(failed)?;
    let mut status = [0; 4];
    stream.read_exact(&mut status).await.map_err(failed)?;
    if &status == b"OKAY" {
        return Ok(());
    }
    let mut size = [0; 4];
    stream.read_exact(&mut size).await.map_err(failed)?;
    let size = std::str::from_utf8(&size).ok().and_then(|s| usize::from_str_radix(s, 16).ok()).unwrap_or(0);
    let mut why = vec![0; size];
    let _ = stream.read_exact(&mut why).await;
    note_failure();
    Err(String::from_utf8_lossy(&why).into_owned())
}

/// Starts `command` on the phone: what is written goes to its input, what it prints comes back.
pub async fn start(serial: &str, command: &str) -> Result<TcpStream> {
    let port = std::env::var("ANDROID_ADB_SERVER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5037u16);
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| {
        note_failure();
        if e.kind() == ErrorKind::ConnectionRefused {
            "adb is not running: start it with `adb start-server`".to_owned()
        } else {
            format!("adb cannot be reached: {e}")
        }
    })?;
    let _ = stream.set_nodelay(true);
    service(&mut stream, &format!("host:transport:{serial}")).await?;
    service(&mut stream, &format!("exec:{command}")).await?;
    Ok(stream)
}

/// Runs `command` on the phone; what it printed.
pub async fn run(serial: &str, command: &str) -> Result<Vec<u8>> {
    let work = async {
        let mut stream = start(serial, command).await?;
        let mut printed = Vec::new();
        stream.read_to_end(&mut printed).await.map_err(|e| format!("adb stopped answering: {e}"))?;
        Ok(printed)
    };
    timeout(SHELL_WAIT, work).await.unwrap_or_else(|_| {
        note_failure();
        Err(format!("the phone did not finish '{}' in time", command.split(' ').next().unwrap_or_default()))
    })
}

/// [`run`], as text.
pub async fn text(serial: &str, command: &str) -> Result<String> {
    Ok(String::from_utf8_lossy(&run(serial, command).await?).trim().to_owned())
}

/// `s` as one word of the phone's shell.
pub fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
