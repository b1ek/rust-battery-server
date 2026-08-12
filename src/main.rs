use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_ADDR: &str = "127.0.0.1:8081";
const SYSFS_ROOT: &str = "/sys/class/power_supply";

#[derive(Debug)]
enum BatteryError {
    NoSysfs,
    NoBattery,
    Unreadable(String),
}

impl std::fmt::Display for BatteryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BatteryError::NoSysfs => write!(f, "power supply sysfs not present on this system"),
            BatteryError::NoBattery => write!(f, "no battery found"),
            BatteryError::Unreadable(d) => write!(f, "battery {d} reported no usable charge data"),
        }
    }
}

fn sysfs_root() -> PathBuf {
    env::var_os("BATTERY_SYSFS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(SYSFS_ROOT))
}

fn read_f64(dir: &Path, attr: &str) -> Option<f64> {
    fs::read_to_string(dir.join(attr)).ok()?.trim().parse().ok()
}

fn read_str(dir: &Path, attr: &str) -> Option<String> {
    Some(fs::read_to_string(dir.join(attr)).ok()?.trim().to_string())
}

fn battery_pair(dir: &Path) -> Option<(f64, f64)> {
    for (now, full) in [
        ("energy_now", "energy_full"),
        ("charge_now", "charge_full"),
    ] {
        if let (Some(n), Some(f)) = (read_f64(dir, now), read_f64(dir, full)) {
            if f > 0.0 {
                return Some((n, f));
            }
        }
    }
    read_f64(dir, "capacity").map(|c| (c, 100.0))
}

fn battery_level() -> Result<f64, BatteryError> {
    let root = sysfs_root();
    let entries = fs::read_dir(&root).map_err(|_| BatteryError::NoSysfs)?;

    let mut names = Vec::new();
    let mut total_now = 0.0;
    let mut total_full = 0.0;
    let mut found = false;

    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort();

    for dir in dirs {
        if read_str(&dir, "type").as_deref() != Some("Battery") {
            continue;
        }
        if matches!(read_str(&dir, "scope").as_deref(), Some("Device")) {
            continue;
        }
        found = true;
        names.push(
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        if let Some((now, full)) = battery_pair(&dir) {
            total_now += now;
            total_full += full;
        }
    }

    if !found {
        return Err(BatteryError::NoBattery);
    }
    if total_full <= 0.0 {
        return Err(BatteryError::Unreadable(names.join(", ")));
    }

    Ok((total_now / total_full * 100.0).clamp(0.0, 100.0))
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let mut head = String::new();
    let _ = write!(
        head,
        "HTTP/1.1 {status}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn handle(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
        return;
    }

    let mut auth_ok = false;
    let mut line = String::new();
    while let Ok(len) = reader.read_line(&mut line) {
        if line.is_empty() || len == 2 {
            break;
        }

        if line.trim().to_lowercase().starts_with("authorization: bearer ") {
            let bearer = &line[22..].to_string();
            if bearer.trim() == "001Ba6qFQlj7HsCvpGw9242s" {
                auth_ok = true;
            }
        }

        line = "".into();
    }

    let mut sink = [0u8; 1024];
    let _ = reader.get_mut().set_read_timeout(Some(Duration::from_millis(50)));
    let _ = reader.get_mut().read(&mut sink);

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");

    match (method, path, auth_ok) {
        ("GET", "/battery-level", true) | ("HEAD", "/battery-level", true) => match battery_level() {
            Ok(level) => {
                let body = format!("{:.2}", level);
                respond(&mut stream, "200 OK", "text/plain; charset=utf-8", &body);
            }
            Err(e) => {
                respond(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain; charset=utf-8",
                    &format!("{e}\n"),
                );
            }
        },
        ("GET", _, _) | ("HEAD", _, _) => respond(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found\n",
        ),
        _ => respond(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "method not allowed\n",
        ),
    }
}

fn main() -> std::io::Result<()> {
    let addr = env::args()
        .nth(1)
        .or_else(|| env::var("BATTERY_ADDR").ok())
        .unwrap_or_else(|| DEFAULT_ADDR.to_string());

    let listener = TcpListener::bind(&addr)?;
    eprintln!("battery-server listening on http://{addr}/battery-level");
    match battery_level() {
        Ok(l) => eprintln!("current battery level: {l:.4}%"),
        Err(e) => eprintln!("warning: {e}"),
    }

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                std::thread::spawn(move || handle(s));
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}
