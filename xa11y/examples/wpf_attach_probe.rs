//! Temporary experiment, not for merging: time attaching to a WPF window.
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use xa11y::AppExt;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (label, script, n) = (&args[1], &args[2], args[3].parse::<u32>().expect("count"));
    for i in 0..n {
        let spawned = Instant::now();
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-File", script])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("ready");
        let ready = spawned.elapsed().as_millis();
        let t = Instant::now();
        let found = xa11y::App::by_pid(child.id(), Duration::from_secs(10));
        let ms = t.elapsed().as_millis();
        let result = match &found {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("ERR {e}"),
        };
        println!(
            "PROBE {label} i={i} pid={} ready_ms={ready} attach_ms={ms} {result}",
            child.id()
        );
        child.kill().expect("kill");
        child.wait().expect("wait");
    }
}
