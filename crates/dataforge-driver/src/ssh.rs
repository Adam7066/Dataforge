//! SSH tunnels through the system's `ssh`, named by a host alias.
//!
//! A tunnel runs `ssh -N -L` with the alias the user connects with in a
//! terminal, so `~/.ssh/config`, the agent, the macOS keychain, and
//! `known_hosts` all apply as they do there. Nothing can be asked for while
//! it runs (`BatchMode`): an alias that needs a typed password or a new host
//! key fails with ssh's own message instead of hanging.
//!
//! The forward listens on a loopback port of its own. If `ssh` exits once the
//! tunnel is up (the network dropped, the bastion restarted), it is started
//! again on the same port, so the database connections behind it reconnect
//! the way they would to a server that came back.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_i18n::t;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::{CONNECT_TIMEOUT, DriverError};

/// How often a starting tunnel is checked for its listener.
const READY_POLL: Duration = Duration::from_millis(100);

/// The longest wait between restarts of a tunnel whose `ssh` keeps exiting.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How much of what `ssh` printed is kept: its last lines, enough for the
/// reason it failed, while a tunnel open for days does not grow.
const LOG_LIMIT: usize = 16 * 1024;

/// A running tunnel; dropping it stops `ssh`.
pub(crate) struct Tunnel {
    port: u16,
    /// What `ssh` printed, across restarts; see [`Tunnel::forward_error`].
    stderr: Log,
    watcher: JoinHandle<()>,
}

type Log = Arc<Mutex<Output>>;

/// What `ssh` printed since it last started.
#[derive(Default)]
struct Output {
    /// Its messages, without the `-v` debug lines.
    text: String,
    /// Whether it set out to listen on the tunnel's port.
    binding: bool,
    /// Whether it then listens there.
    listening: bool,
}

impl Output {
    fn push(&mut self, line: &str, local: u16) {
        // `-v` is there for two lines that together say `ssh` itself holds
        // the port: "listening on" comes before the bind, and the listener
        // channel only after it succeeds ("new [port listener]" before
        // OpenSSH 9, "new port-listener [port listener] (…)" since). The
        // command line's forward is set up before any from the config, and
        // with `ExitOnForwardFailure` a failed one ends `ssh` at once. The
        // other debug lines are noise in an error message.
        if let Some(rest) = line.strip_prefix("debug1: ") {
            if rest == format!("Local forwarding listening on 127.0.0.1 port {local}.") {
                self.binding = true;
            } else if self.binding
                && rest.starts_with("channel ")
                && rest.contains(": new ")
                && rest.contains("[port listener]")
            {
                self.listening = true;
            }
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(line);
        if self.text.len() > LOG_LIMIT {
            let mut cut = self.text.len() - LOG_LIMIT;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            let start = self.text[cut..].find('\n').map_or(cut, |at| cut + at + 1);
            self.text.drain(..start);
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        // The watcher owns the child, which is killed when dropped.
        self.watcher.abort();
    }
}

/// Where `ssh` forwards to, and through which alias.
#[derive(Clone)]
struct Route {
    alias: String,
    host: String,
    port: u16,
    local: u16,
}

impl Tunnel {
    /// Start `ssh` to `alias`, forwarding a loopback port to `host:port` as
    /// the bastion sees it, and wait until it listens.
    pub(crate) async fn open(alias: &str, host: &str, port: u16) -> Result<Arc<Self>, DriverError> {
        check_alias(alias)?;
        let route = Route {
            alias: alias.to_owned(),
            host: host.to_owned(),
            port,
            local: free_port()?,
        };
        let stderr = Log::default();
        let child = start(&route, &stderr).await?;
        let watcher = tokio::spawn(watch(route.clone(), child, stderr.clone()));
        Ok(Arc::new(Self {
            port: route.local,
            stderr,
            watcher,
        }))
    }

    /// Why the SSH host could not reach the database, when it said so since
    /// the last call: ssh reports a forward it could not open as
    /// `channel 2: open failed: connect failed: …` while the connection
    /// through it only sees a reset.
    pub(crate) fn forward_error(&self) -> Option<String> {
        let mut log = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let reason = log
            .text
            .lines()
            .rev()
            .find_map(|line| line.split_once("open failed: ").map(|(_, why)| why))
            .map(str::to_owned);
        log.text.clear();
        reason
    }

    /// The loopback address to connect the database driver to.
    pub(crate) fn local_port(&self) -> u16 {
        self.port
    }
}

/// An alias is passed as `ssh`'s destination; one that looks like an
/// option (or carries spaces) would be read as something else.
fn check_alias(alias: &str) -> Result<(), DriverError> {
    if alias.is_empty() || alias.starts_with('-') || alias.chars().any(char::is_whitespace) {
        return Err(DriverError::Ssh(
            t!("ssh.invalid_alias", alias = alias).into_owned(),
        ));
    }
    Ok(())
}

/// A loopback port nothing listens on now; `ssh` binds it a moment later.
fn free_port() -> Result<u16, DriverError> {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|err| DriverError::Ssh(t!("ssh.no_local_port", error = err).into_owned()))
}

/// The `ssh` command for `route`.
fn command(route: &Route) -> Command {
    // An IPv6 address is bracketed so its colons are not read as separators.
    let host = if route.host.contains(':') {
        format!("[{}]", route.host)
    } else {
        route.host.clone()
    };
    let mut command = Command::new("ssh");
    command
        // `-v` for the line that says the forward listens; see `Output`.
        .args(["-v", "-N", "-T"])
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "ExitOnForwardFailure=yes"])
        .args(["-o", "ServerAliveInterval=15"])
        .args(["-o", "ServerAliveCountMax=3"])
        .arg("-L")
        .arg(format!("127.0.0.1:{}:{host}:{}", route.local, route.port))
        .arg("--")
        .arg(&route.alias)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // No console window flashing up for a GUI app's child.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Start `ssh` and wait until its forward listens, or report why it exited.
async fn start(route: &Route, stderr: &Log) -> Result<Child, DriverError> {
    let mut child = command(route).spawn().map_err(|err| {
        DriverError::Ssh(match err.kind() {
            std::io::ErrorKind::NotFound => t!("ssh.not_found").into_owned(),
            _ => t!("ssh.spawn_failed", error = err).into_owned(),
        })
    })?;
    *stderr.lock().unwrap_or_else(|e| e.into_inner()) = Output::default();
    let mut reader = None;
    if let Some(pipe) = child.stderr.take() {
        let (stderr, local) = (stderr.clone(), route.local);
        reader = Some(tokio::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut output = stderr.lock().unwrap_or_else(|e| e.into_inner());
                output.push(&line, local);
            }
        }));
    }
    let ready = async {
        loop {
            if let Some(status) = child.try_wait().map_err(|err| {
                DriverError::Ssh(t!("ssh.status_failed", error = err).into_owned())
            })? {
                // Let the reader catch the last lines, which say why.
                if let Some(reader) = reader.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(1), reader).await;
                }
                let text = stderr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .text
                    .clone();
                return Err(exited(&route.alias, status, &text));
            }
            // Trust `ssh`'s word, not a connection to the port: another
            // program could be listening there, and the driver would send
            // it the password. With `ExitOnForwardFailure` such a port
            // makes `ssh` exit instead.
            if stderr.lock().unwrap_or_else(|e| e.into_inner()).listening {
                return Ok(());
            }
            tokio::time::sleep(READY_POLL).await;
        }
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, ready).await {
        Ok(Ok(())) => Ok(child),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(DriverError::Ssh(
            t!(
                "ssh.timeout",
                seconds = CONNECT_TIMEOUT.as_secs(),
                alias = route.alias
            )
            .into_owned(),
        )),
    }
}

fn exited(alias: &str, status: std::process::ExitStatus, stderr: &str) -> DriverError {
    let detail = stderr.trim();
    let detail = if detail.is_empty() {
        t!("ssh.exited", status = status).into_owned()
    } else {
        detail.to_owned()
    };
    DriverError::Ssh(t!("ssh.tunnel_failed", alias = alias, detail = detail).into_owned())
}

/// Keep the tunnel up: when `ssh` exits, start it again, waiting longer
/// after each failure.
async fn watch(route: Route, mut child: Child, stderr: Log) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let _ = child.wait().await;
        loop {
            tokio::time::sleep(backoff).await;
            match start(&route, &stderr).await {
                Ok(next) => {
                    child = next;
                    backoff = Duration::from_secs(1);
                    break;
                }
                Err(_) => backoff = (backoff * 2).min(MAX_BACKOFF),
            }
        }
    }
}

/// The host aliases in the user's `~/.ssh/config` and the files it
/// includes, in order and without repeats. Patterns (`*`, `?`, `!`) are left
/// out: they match hosts rather than name one.
pub fn host_aliases() -> Vec<String> {
    let Some(dir) = ssh_dir() else {
        return Vec::new();
    };
    let mut aliases = Vec::new();
    collect(
        &dir.join("config"),
        &dir,
        &mut aliases,
        &mut HashSet::new(),
        0,
    );
    aliases
}

fn ssh_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".ssh"))
}

/// Read `file`'s `Host` names into `aliases`, following `Include`.
fn collect(
    file: &Path,
    dir: &Path,
    aliases: &mut Vec<String>,
    read: &mut HashSet<PathBuf>,
    depth: usize,
) {
    // ssh allows 16 levels of Include. A file already read adds no new
    // host, so `Include *` in every file cannot multiply the reads.
    if depth > 16 || !read.insert(file.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    for line in text.lines() {
        let Some((keyword, rest)) = split_directive(line) else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("host") {
            for name in words(rest) {
                let pattern = name.contains(['*', '?', '!']);
                if !pattern && !aliases.iter().any(|known| known == &name) {
                    aliases.push(name);
                }
            }
        } else if keyword.eq_ignore_ascii_case("include") {
            for pattern in words(rest) {
                for path in expand_include(&pattern, dir) {
                    collect(&path, dir, aliases, read, depth + 1);
                }
            }
        }
    }
}

/// A config line's keyword and arguments: `Keyword args` or `Keyword=args`.
fn split_directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let (keyword, rest) = line.split_at(end);
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    Some((keyword, rest))
}

/// Arguments split on whitespace, with double quotes grouping.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The files an `Include` names: relative to `~/.ssh`, with `~` and `*` /
/// `?` in the file name (not in directories) expanded, sorted as ssh does.
fn expand_include(pattern: &str, dir: &Path) -> Vec<PathBuf> {
    let path = match pattern.strip_prefix("~/") {
        Some(rest) => match dir.parent() {
            Some(home) => home.join(rest),
            None => return Vec::new(),
        },
        None if Path::new(pattern).is_absolute() => PathBuf::from(pattern),
        None => dir.join(pattern),
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|file| file.to_str())
                .is_some_and(|file| glob_match(name, file))
        })
        .collect();
    matches.sort();
    matches
}

/// `*` and `?` matching for a file name.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_come_from_the_config_and_its_includes() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".ssh");
        std::fs::create_dir_all(dir.join("config.d")).unwrap();
        std::fs::write(
            dir.join("config"),
            "# comment\n\
             Include config.d/*.conf\n\
             Host bastion prod-db\n  HostName 10.0.0.1\n\
             Host *.internal !skip\n\
             host=staging\n\
             Host \"quoted name\" bastion\n",
        )
        .unwrap();
        std::fs::write(dir.join("config.d/b.conf"), "Host from-b\n").unwrap();
        std::fs::write(dir.join("config.d/a.conf"), "HOST from-a\n").unwrap();
        std::fs::write(dir.join("config.d/ignored.txt"), "Host nope\n").unwrap();

        let mut aliases = Vec::new();
        collect(
            &dir.join("config"),
            &dir,
            &mut aliases,
            &mut HashSet::new(),
            0,
        );
        assert_eq!(
            aliases,
            [
                "from-a",
                "from-b",
                "bastion",
                "prod-db",
                "staging",
                "quoted name"
            ]
        );
    }

    #[test]
    fn an_include_that_includes_itself_stops() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".ssh");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config"), "Include config\nHost loop\n").unwrap();
        let mut aliases = Vec::new();
        collect(
            &dir.join("config"),
            &dir,
            &mut aliases,
            &mut HashSet::new(),
            0,
        );
        assert_eq!(aliases, ["loop"]);
    }

    #[test]
    fn includes_of_every_file_read_each_once() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".ssh");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["config", "a", "b", "c"] {
            std::fs::write(dir.join(name), format!("Include *\nHost {name}-host\n")).unwrap();
        }
        let mut aliases = Vec::new();
        let mut read = HashSet::new();
        collect(&dir.join("config"), &dir, &mut aliases, &mut read, 0);
        assert_eq!(read.len(), 4);
        // Each file's includes come before its own hosts, depth first.
        assert_eq!(aliases, ["c-host", "b-host", "a-host", "config-host"]);
    }

    #[test]
    fn only_a_listener_after_binding_the_port_makes_the_tunnel_ready() {
        const BOUND: &str =
            "debug1: channel 0: new port-listener [port listener] (inactive timeout: 0.000000)";
        // As `ssh` printed it when another program held the port.
        let mut output = Output::default();
        for line in [
            "debug1: Local forwarding listening on 127.0.0.1 port 40000.",
            "bind [127.0.0.1]:40000: Address already in use",
            "channel_setup_fwd_listener_tcpip: cannot listen to port: 40000",
            "Could not request local forwarding.",
        ] {
            output.push(line, 40000);
        }
        assert!(!output.listening);
        assert!(output.text.ends_with("Could not request local forwarding."));
        assert!(!output.text.contains("debug1"));

        let mut output = Output::default();
        output.push(
            "debug1: Local forwarding listening on 127.0.0.1 port 4000.",
            40000,
        );
        output.push(BOUND, 40000);
        assert!(!output.listening, "another port");

        for bound in [BOUND, "debug1: channel 0: new [port listener]"] {
            let mut output = Output::default();
            output.push(
                "debug1: Local forwarding listening on 127.0.0.1 port 40000.",
                40000,
            );
            output.push(bound, 40000);
            assert!(output.listening, "{bound}");
        }
    }

    #[test]
    fn the_log_keeps_its_last_lines() {
        let mut output = Output::default();
        for n in 0..10_000 {
            output.push(
                &format!("channel {n}: open failed: connect failed: 測試"),
                1,
            );
        }
        assert!(output.text.len() <= LOG_LIMIT);
        assert!(output.text.starts_with("channel "));
        assert!(
            output
                .text
                .ends_with("channel 9999: open failed: connect failed: 測試")
        );
    }

    #[test]
    fn globs_match_file_names() {
        assert!(glob_match("*.conf", "a.conf"));
        assert!(glob_match("host?", "host1"));
        assert!(!glob_match("*.conf", "a.txt"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn an_alias_that_reads_as_an_option_is_refused() {
        assert!(check_alias("-oProxyCommand=x").is_err());
        assert!(check_alias("two words").is_err());
        assert!(check_alias("prod-db").is_ok());
    }

    #[tokio::test]
    async fn a_failing_ssh_reports_its_message() {
        // An alias with no config resolves as a host name that does not exist.
        let err = match Tunnel::open("dataforge-no-such-host.invalid", "localhost", 5432).await {
            Ok(_) => panic!("opened"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("dataforge-no-such-host.invalid")
                || err.contains("ssh command wasn't found"),
            "{err}"
        );
    }
}
