mod image_cache;
mod wayland;

use anyhow::{bail, Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wayland::WaylandApp;
use wayland_client::{Connection, QueueHandle};

fn state_dir() -> PathBuf {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".local/state"))
}

fn socket_path() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("superbg.sock")
}

fn write_state(path: &Path, value: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{value}\n"));
}

fn random_different(cur: usize, count: usize) -> usize {
    if count <= 1 {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(1);
    (cur + 1 + (nanos % (count - 1))) % count
}

fn connect_hyprland() -> Option<UnixStream> {
    let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let rt = env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
    let s = UnixStream::connect(PathBuf::from(rt).join("hypr").join(sig).join(".socket2.sock")).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(s)
}

fn handle_cmd(cmd: &str, app: &mut WaylandApp, qh: &QueueHandle<WaylandApp>, idx_file: &Path, mode_file: &Path) -> String {
    let mut parts = cmd.split_whitespace();
    match parts.next() {
        Some("next") => {
            app.set_index((app.current_idx + 1) % app.count.max(1), qh);
            write_state(idx_file, &app.current_idx.to_string());
            format!("ok {}\n", app.current_idx)
        }
        Some("random") => {
            let next = random_different(app.current_idx, app.count);
            app.set_index(next, qh);
            write_state(idx_file, &app.current_idx.to_string());
            format!("ok {}\n", app.current_idx)
        }
        Some("set") => match parts.next().and_then(|s| s.parse::<usize>().ok()) {
            Some(i) => {
                app.set_index(i, qh);
                write_state(idx_file, &app.current_idx.to_string());
                format!("ok {}\n", app.current_idx)
            }
            None => "err invalid index\n".into(),
        },
        Some("mode") => match parts.next() {
            Some(m) => match app.set_mode(m.to_string(), qh) {
                Ok(()) => {
                    write_state(mode_file, m);
                    format!("ok {} {}\n", app.mode, app.current_idx)
                }
                Err(e) => format!("err {e}\n"),
            },
            None => "err missing mode\n".into(),
        },
        Some("status") => format!("{} {}\n", app.mode, app.current_idx),
        _ => "err unknown command\n".into(),
    }
}

fn run_daemon(dir: PathBuf, mode: String, hyprland: bool, debounce_ms: u64) -> Result<()> {
    let sdir = state_dir();
    let idx_file = sdir.join("wallpaper-index");
    let mode_file = sdir.join("wallpaper-mode");
    let initial_idx = fs::read_to_string(&idx_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    write_state(&mode_file, &mode);

    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = conn.new_event_queue::<WaylandApp>();
    let qh = queue.handle();

    let mut app = WaylandApp::new(dir, mode, initial_idx)?;
    conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut app)?;
    app.init_feedback(&qh);
    queue.roundtrip(&mut app)?;
    app.init_surfaces(&qh);
    queue.roundtrip(&mut app)?;

    let sock_path = socket_path();
    let _ = fs::remove_file(&sock_path);
    let ctrl = UnixListener::bind(&sock_path)?;
    ctrl.set_nonblocking(true)?;

    let mut hypr = if hyprland { connect_hyprland() } else { None };
    let mut hypr_buf = String::new();
    let mut deadline: Option<Instant> = None;
    let debounce = Duration::from_millis(debounce_ms);

    loop {
        queue.dispatch_pending(&mut app)?;
        conn.flush()?;

        if let Some(t) = deadline {
            if Instant::now() >= t {
                deadline = None;
                let next = random_different(app.current_idx, app.count);
                app.set_index(next, &qh);
                write_state(&idx_file, &app.current_idx.to_string());
                continue;
            }
        }

        let Some(guard) = conn.prepare_read() else { continue; };
        let timeout = deadline
            .map(|t| t.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32)
            .unwrap_or(-1);

        let wl_fd = guard.connection_fd();
        let ctrl_fd = ctrl.as_fd();
        let (wl_rev, ctrl_rev, hypr_rev) = if let Some(hfd) = hypr.as_ref().map(|s| s.as_fd()) {
            let mut fds = [
                PollFd::new(&wl_fd, PollFlags::IN),
                PollFd::new(&ctrl_fd, PollFlags::IN),
                PollFd::new(&hfd, PollFlags::IN),
            ];
            let _ = poll(&mut fds, timeout);
            (fds[0].revents(), fds[1].revents(), Some(fds[2].revents()))
        } else {
            let mut fds = [
                PollFd::new(&wl_fd, PollFlags::IN),
                PollFd::new(&ctrl_fd, PollFlags::IN),
            ];
            let _ = poll(&mut fds, timeout);
            (fds[0].revents(), fds[1].revents(), None)
        };

        if wl_rev.contains(PollFlags::IN) {
            let _ = guard.read();
        } else {
            drop(guard);
        }

        if ctrl_rev.contains(PollFlags::IN) {
            while let Ok((mut s, _)) = ctrl.accept() {
                let mut line = String::new();
                if BufReader::new(&s).read_line(&mut line).is_ok() {
                    let reply = handle_cmd(&line, &mut app, &qh, &idx_file, &mode_file);
                    let _ = s.write_all(reply.as_bytes());
                }
            }
        }

        if let Some(rev) = hypr_rev {
            if rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                let mut drop_hypr = false;
                if let Some(s) = hypr.as_mut() {
                    let mut tmp = [0u8; 4096];
                    loop {
                        match s.read(&mut tmp) {
                            Ok(0) => { drop_hypr = true; break; }
                            Ok(n) => {
                                hypr_buf.push_str(&String::from_utf8_lossy(&tmp[..n]));
                                while let Some(nl) = hypr_buf.find('\n') {
                                    if hypr_buf[..nl].starts_with("workspace>>") {
                                        deadline = Some(Instant::now() + debounce);
                                    }
                                    hypr_buf.drain(..=nl);
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(_) => { drop_hypr = true; break; }
                        }
                    }
                }
                if drop_hypr {
                    hypr = None;
                    hypr_buf.clear();
                }
            }
        }
    }
}

fn send_cmd(cmd: &str) -> Result<()> {
    let mut s = UnixStream::connect(socket_path())?;
    s.write_all(format!("{cmd}\n").as_bytes())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    if let Some(err) = reply.strip_prefix("err ") {
        bail!("{}", err.trim());
    }
    print!("{reply}");
    Ok(())
}

fn main() -> Result<()> {
    let mut pargs = pico_args::Arguments::from_env();
    match pargs.subcommand()?.as_deref() {
        Some("daemon") => {
            let dir: PathBuf = pargs.value_from_str("--dir")?;
            let saved_mode = fs::read_to_string(state_dir().join("wallpaper-mode"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|m| m == "dark" || m == "light")
                .unwrap_or_else(|| "dark".into());
            let mode: String = pargs.opt_value_from_str("--mode")?.unwrap_or(saved_mode);
            let hyprland = pargs.contains("--hyprland");
            let debounce_ms: u64 = pargs.opt_value_from_str("--debounce-ms")?.unwrap_or(100);
            run_daemon(dir, mode, hyprland, debounce_ms)
        }
        Some("bake") => {
            let sock: PathBuf = pargs.value_from_str("--sock")?;
            let drm: PathBuf = pargs.value_from_str("--drm")?;
            let dir: PathBuf = pargs.value_from_str("--dir")?;
            let mode: String = pargs.value_from_str("--mode")?;
            let w: u32 = pargs.value_from_str("--w")?;
            let h: u32 = pargs.value_from_str("--h")?;
            image_cache::run_baker(&sock, &drm, &dir, &mode, w, h)
        }
        Some("next") => send_cmd("next"),
        Some("random") => send_cmd("random"),
        Some("status") => send_cmd("status"),
        Some("set") => send_cmd(&format!("set {}", pargs.free_from_str::<usize>()?)),
        Some("mode") => send_cmd(&format!("mode {}", pargs.free_from_str::<String>()?)),
        _ => bail!(
            "usage:\n  superbg daemon --dir <path> [--mode dark|light] [--hyprland] [--debounce-ms 100]\n  superbg <next|random|set <idx>|mode <dark|light>|status>"
        ),
    }
}
