//! Archipelago `MultiServer` child-process supervisor: starts, pipes console I/O,
//! cleanly flushes `/save` on stop, and restarts seamlessly after `/cog-swap`.
use crate::{ap_env::ServerCommand, Error, Result};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_LOG_LINES: usize = 500;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub cmd: ServerCommand,
    pub multidata: PathBuf,
    pub port: u16,
    pub password: Option<String>,
    pub bind_host: Option<String>,
}

pub type LineCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ServerSupervisor {
    config: ServerConfig,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    logs: Arc<Mutex<VecDeque<String>>>,
    on_line: Option<LineCallback>,
}

impl ServerSupervisor {
    pub fn new(config: ServerConfig, on_line: Option<LineCallback>) -> Self {
        Self {
            config,
            child: None,
            stdin: None,
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES))),
            on_line,
        }
    }

    pub fn logs_handle(&self) -> Arc<Mutex<VecDeque<String>>> {
        self.logs.clone()
    }

    pub fn is_running(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn start(&mut self) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        if !self.config.multidata.is_file() {
            return Err(Error::new(
                "missing_multidata",
                format!(
                    "Cannot start MultiServer: {} does not exist.",
                    self.config.multidata.display()
                ),
            ));
        }

        let mut command = match &self.config.cmd {
            ServerCommand::Binary(bin) => Command::new(bin),
            ServerCommand::PythonScript { python, script } => {
                let mut c = Command::new(python);
                c.arg("-u").arg(script);
                if let Some(dir) = script.parent() {
                    c.current_dir(dir);
                }
                c
            }
        };

        command
            .arg(&self.config.multidata)
            .arg("--port")
            .arg(self.config.port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(pw) = &self.config.password {
            if !pw.is_empty() {
                command.arg("--password").arg(pw);
            }
        }
        if let Some(host) = &self.config.bind_host {
            if !host.is_empty() {
                command.arg("--host").arg(host);
            }
        }

        let mut child = command.spawn().map_err(|e| {
            Error::new(
                "server_start_failed",
                format!("Could not start Archipelago MultiServer: {e}"),
            )
        })?;

        let stdin = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            spawn_reader(stdout, self.logs.clone(), self.on_line.clone(), "");
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_reader(stderr, self.logs.clone(), self.on_line.clone(), "[stderr] ");
        }

        self.stdin = stdin;
        self.child = Some(child);
        Ok(())
    }

    /// Sends a console command line to `MultiServer` (e.g., `/save`, `/players`, `/send ...`).
    pub fn send_command(&mut self, line: &str) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(Error::new(
                "server_not_running",
                "Archipelago MultiServer is not running.",
            ));
        };
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        Ok(())
    }

    /// Flushes `.apsave` via `/save`, requests clean exit, and falls back to kill on timeout.
    pub fn graceful_stop(&mut self, timeout: Duration) -> Result<()> {
        if !self.is_running() {
            self.child = None;
            self.stdin = None;
            return Ok(());
        }
        let _ = self.send_command("/save");
        std::thread::sleep(Duration::from_millis(400));
        let _ = self.send_command("/exit");
        // Drop stdin so processes reading EOF exit promptly.
        self.stdin = None;

        let deadline = Instant::now() + timeout;
        if let Some(child) = self.child.as_mut() {
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.child = None;
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
        Ok(())
    }

    pub fn restart_with(&mut self, multidata: &Path) -> Result<()> {
        self.graceful_stop(Duration::from_secs(5))?;
        self.config.multidata = multidata.to_path_buf();
        self.start()
    }
}

impl Drop for ServerSupervisor {
    fn drop(&mut self) {
        let _ = self.graceful_stop(Duration::from_secs(2));
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    logs: Arc<Mutex<VecDeque<String>>>,
    on_line: Option<LineCallback>,
    prefix: &'static str,
) {
    std::thread::spawn(move || {
        let buf = BufReader::new(reader);
        for line in buf.lines().map_while(std::result::Result::ok) {
            let formatted = if prefix.is_empty() {
                line
            } else {
                format!("{prefix}{line}")
            };
            if let Ok(mut q) = logs.lock() {
                if q.len() >= MAX_LOG_LINES {
                    q.pop_front();
                }
                q.push_back(formatted.clone());
            }
            if let Some(cb) = &on_line {
                cb(&formatted);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_python() -> &'static str {
        for cand in ["python3", "python"] {
            if Command::new(cand)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return cand;
            }
        }
        "python3"
    }

    #[test]
    fn supervises_mock_multiserver_save_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("MultiServer.py");
        let md = tmp.path().join("current.archipelago");
        let marker = tmp.path().join("saved_marker.txt");
        std::fs::write(&md, b"mock").unwrap();
        let py_src = format!(
            "import sys\nprint('MOCK_SERVER_READY', flush=True)\nfor line in sys.stdin:\n    cmd = line.strip()\n    if cmd == '/save':\n        with open({:?}, 'w') as f:\n            f.write('saved')\n        print('SAVED_OK', flush=True)\n    elif cmd == '/exit':\n        print('BYE', flush=True)\n        break\n",
            marker.to_string_lossy()
        );
        std::fs::write(&script, py_src).unwrap();

        let cfg = ServerConfig {
            cmd: ServerCommand::PythonScript {
                python: PathBuf::from(test_python()),
                script,
            },
            multidata: md.clone(),
            port: 38281,
            password: None,
            bind_host: None,
        };
        let mut sup = ServerSupervisor::new(cfg, None);
        sup.start().unwrap();
        assert!(sup.is_running());

        sup.graceful_stop(Duration::from_secs(3)).unwrap();
        assert!(!sup.is_running());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "saved");

        // Restart cleanly
        sup.restart_with(&md).unwrap();
        assert!(sup.is_running());
        sup.graceful_stop(Duration::from_secs(3)).unwrap();
    }
}
