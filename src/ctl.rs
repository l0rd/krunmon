//! `krunmon ctl SOCKET REQUEST` sends one request to the control socket of a
//! monitor, as Podman does, and prints the reply. It is meant for debugging,
//! and for running krunmon without Podman.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Longer than the monitor waits for a container to start.
const TIMEOUT: Duration = Duration::from_secs(90);

/// Returns 0 if the request succeeded, 1 if it failed, 2 on a usage error.
pub fn run(args: &[String]) -> i32 {
    let [socket, request] = args else {
        eprintln!(
            "usage: krunmon ctl SOCKET REQUEST\n\n\
             REQUEST is a JSON object, such as {{\"op\":\"start\"}}, \
             {{\"op\":\"kill\",\"signal\":15}}, {{\"op\":\"terminate\"}} or {{\"op\":\"delete\"}}"
        );
        return 2;
    };
    match send(socket, request) {
        Ok(reply) => {
            println!("{reply}");
            match serde_json::from_str::<serde_json::Value>(&reply) {
                Ok(v) if v.get("error").is_none() => 0,
                _ => 1,
            }
        }
        Err(e) => {
            eprintln!("krunmon ctl: {socket}: {e}");
            1
        }
    }
}

fn send(socket: &str, request: &str) -> std::io::Result<String> {
    // Socket paths are limited to about 100 bytes, and run directories are
    // often longer: connect relative to the directory of the socket.
    let path = Path::new(socket);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::env::set_current_dir(dir)?;
    }
    let name = path.file_name().map(Path::new).unwrap_or(path);
    let mut stream = UnixStream::connect(name)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.write_all(format!("{}\n", request.trim()).as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    if reply.is_empty() {
        return Err(std::io::Error::other("the monitor closed the connection"));
    }
    Ok(reply.trim_end().to_string())
}
