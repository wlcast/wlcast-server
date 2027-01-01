//! Remote-to-local URL routing with loopback/domain remote overrides.
//!
//! Remote apps invoke `seam-server --open-url <url>` (e.g. via `BROWSER` or `xdg-open` wrapper).
//! The helper talks to the running `seam-server`'s local Unix socket; if a client is connected,
//! local URL forwarding is enabled, and the URL does not match a remote-only rule (`localhost`,
//! `127.0.0.1`, `::1`, or configured `--remote-url-domain`), the server forwards `S2C::OpenUrl`
//! to the client's local OS browser. Otherwise it opens in the remote fallback browser.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// Configuration for URL routing on `seam-server`.
#[derive(Debug, Clone, Default)]
pub struct UrlRoutingConfig {
    /// Domain patterns that should always open in the remote browser instead of the local client
    /// (e.g. `intranet.corp`, `*.internal.example`). Loopback hosts are always kept remote.
    pub remote_domains: Vec<String>,
    /// Optional explicit remote browser binary/command used when opening a URL remotely.
    pub remote_browser: Option<String>,
    /// Optional path for the local Unix socket receiving `--open-url` requests.
    pub socket_path: Option<PathBuf>,
}

/// Default Unix socket path for `--open-url` IPC.
pub fn default_open_url_socket_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("SEAM_OPEN_URL_SOCKET") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return PathBuf::from(runtime_dir).join("seam-open-url.sock");
        }
    }
    PathBuf::from("/tmp/seam-open-url.sock")
}

/// Validate that `url` is a safe `http://` or `https://` URL without control characters.
pub fn is_valid_http_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 4096 {
        return false;
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return false;
    }
    if url.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace()) {
        return false;
    }
    extract_url_host(url).is_some()
}

/// Extract the lowercased host from an `http://` or `https://` URL (stripping userinfo, port, brackets).
pub fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, _) = after_open.split_once(']')?;
        ipv6
    } else {
        host_port
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Returns `true` if `url` should be opened in the remote browser rather than forwarded locally.
///
/// Loopback hosts (`localhost`, `*.localhost`, `127.0.0.0/8`, `::1`, `0.0.0.0`) are always kept
/// remote so OAuth callbacks and local dev servers keep working, along with any configured
/// `remote_domains` rules (`exact.host`, `*.suffix`, or `.suffix`).
pub fn should_open_remotely(url: &str, remote_domains: &[String]) -> bool {
    let Some(host) = extract_url_host(url) else {
        return true;
    };
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host == "0.0.0.0"
        || host.starts_with("127.")
    {
        return true;
    }
    for raw_rule in remote_domains {
        let rule = raw_rule.trim().trim_end_matches('.').to_ascii_lowercase();
        if rule.is_empty() {
            continue;
        }
        if let Some(suffix) = rule.strip_prefix("*.") {
            if host == suffix || host.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if let Some(suffix) = rule.strip_prefix('.') {
            if host == suffix || host.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if host == rule {
            return true;
        }
    }
    false
}

/// Open `url` inside the remote environment using `--remote-browser` or an auto-detected browser.
/// Sets `SEAM_URL_FORWARD_BYPASS=1` so recursive `BROWSER`/`xdg-open` invocations never loop.
pub fn open_url_in_remote_browser(
    url: &str,
    remote_browser: Option<&str>,
    env_overrides: &[(&str, String)],
) -> Result<(), String> {
    if !is_valid_http_url(url) {
        return Err(format!("refusing to open invalid URL: {url:?}"));
    }

    let mut candidates: Vec<String> = Vec::new();
    if let Some(b) = remote_browser.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(b.to_string());
    } else if let Ok(b) = std::env::var("SEAM_REMOTE_BROWSER") {
        let b = b.trim();
        if !b.is_empty() {
            candidates.push(b.to_string());
        }
    }
    let bypass_active = std::env::var("SEAM_URL_FORWARD_BYPASS").as_deref() == Ok("1");
    for fallback in [
        "google-chrome",
        "chromium",
        "chromium-browser",
        "firefox",
        "xdg-open",
    ] {
        if fallback == "xdg-open" && bypass_active {
            continue;
        }
        if !candidates.iter().any(|c| c == fallback) {
            candidates.push(fallback.to_string());
        }
    }

    let mut last_err = String::from("no remote browser found");
    for bin in candidates {
        let mut cmd = Command::new(&bin);
        cmd.arg(url)
            .env("SEAM_URL_FORWARD_BYPASS", "1")
            .env_remove("BROWSER")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }
        match cmd.spawn() {
            Ok(_) => {
                tracing::info!("opened URL remotely via {bin}: {url}");
                return Ok(());
            }
            Err(e) => {
                last_err = format!("{bin}: {e}");
            }
        }
    }
    Err(format!("failed to open URL remotely: {last_err}"))
}

/// Shared hub connecting the server's local `--open-url` IPC listener to the active WebRTC session.
pub struct UrlForwardHub {
    config: UrlRoutingConfig,
    socket_path: PathBuf,
    client_enabled: AtomicBool,
    next_session_id: AtomicU64,
    active_tx: Mutex<Option<(u64, mpsc::Sender<String>)>>,
}

impl UrlForwardHub {
    pub fn new(config: UrlRoutingConfig) -> Arc<Self> {
        let socket_path = config
            .socket_path
            .clone()
            .unwrap_or_else(default_open_url_socket_path);
        Arc::new(Self {
            config,
            socket_path,
            client_enabled: AtomicBool::new(true),
            next_session_id: AtomicU64::new(1),
            active_tx: Mutex::new(None),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn config(&self) -> &UrlRoutingConfig {
        &self.config
    }

    pub fn register_session(&self) -> (u64, mpsc::Receiver<String>) {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.client_enabled.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.active_tx.lock() {
            *guard = Some((id, tx));
        }
        (id, rx)
    }

    pub fn unregister_session(&self, session_id: u64) {
        if let Ok(mut guard) = self.active_tx.lock() {
            if guard.as_ref().is_some_and(|(id, _)| *id == session_id) {
                *guard = None;
            }
        }
    }

    pub fn set_client_enabled(&self, enabled: bool) {
        self.client_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Route an incoming URL: returns `true` if forwarded to the active client, `false` if it
    /// should be opened remotely.
    pub fn try_forward_to_client(&self, url: &str) -> bool {
        if !is_valid_http_url(url) {
            return false;
        }
        if !self.client_enabled.load(Ordering::Relaxed) {
            return false;
        }
        if should_open_remotely(url, &self.config.remote_domains) {
            return false;
        }
        let Ok(mut guard) = self.active_tx.lock() else {
            return false;
        };
        if let Some((_, ref tx)) = *guard {
            if tx.send(url.to_string()).is_ok() {
                return true;
            }
            *guard = None;
        }
        false
    }
}

/// Spawn the background Unix domain socket listener for `--open-url` IPC (Linux/Unix).
#[cfg(unix)]
pub fn spawn_url_forward_listener(
    hub: Arc<UrlForwardHub>,
    env_overrides: Vec<(String, String)>,
    stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let path = hub.socket_path().to_path_buf();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("failed to bind URL forward socket {}: {e}", path.display());
            return None;
        }
    };
    let _ = listener.set_nonblocking(true);
    tracing::info!("URL forward socket listening on {}", path.display());

    std::thread::Builder::new()
        .name("seam-url-router".into())
        .spawn(move || {
            let env_refs: Vec<(&str, String)> =
                env_overrides.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut line = String::new();
                        let read_ok = {
                            let mut reader = BufReader::new(&stream);
                            reader.read_line(&mut line).is_ok()
                        };
                        if !read_ok {
                            continue;
                        }
                        let url = line.trim();
                        if !is_valid_http_url(url) {
                            let _ = stream.write_all(b"INVALID\n");
                            continue;
                        }
                        if hub.try_forward_to_client(url) {
                            tracing::info!("forwarded URL to local client: {url}");
                            let _ = stream.write_all(b"LOCAL\n");
                        } else {
                            let res = open_url_in_remote_browser(
                                url,
                                hub.config().remote_browser.as_deref(),
                                &env_refs,
                            );
                            if let Err(e) = res {
                                tracing::warn!("{e}");
                            }
                            let _ = stream.write_all(b"REMOTE\n");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        tracing::debug!("url forward accept error: {e}");
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            let _ = std::fs::remove_file(&path);
        })
        .ok()
}

#[cfg(not(unix))]
pub fn spawn_url_forward_listener(
    _hub: Arc<UrlForwardHub>,
    _env_overrides: Vec<(String, String)>,
    _stop: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    None
}

/// CLI helper (`seam-server --open-url <url>`): sends `url` to the local `seam-server` socket,
/// falling back to the remote browser if `SEAM_URL_FORWARD_BYPASS=1` or no server is listening.
pub fn cli_open_url(
    url: &str,
    socket_path: Option<&Path>,
    remote_browser: Option<&str>,
) -> Result<(), String> {
    if !is_valid_http_url(url) {
        return Err(format!("invalid or unsupported URL scheme: {url:?}"));
    }
    if std::env::var("SEAM_URL_FORWARD_BYPASS").as_deref() == Ok("1") {
        return open_url_in_remote_browser(url, remote_browser, &[]);
    }

    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let path = socket_path
            .map(PathBuf::from)
            .unwrap_or_else(default_open_url_socket_path);
        if let Ok(mut stream) = UnixStream::connect(&path) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            if writeln!(stream, "{url}").is_ok() {
                let mut reply = String::new();
                let mut reader = BufReader::new(stream);
                if reader.read_line(&mut reply).is_ok() {
                    let r = reply.trim();
                    if r == "LOCAL" || r == "REMOTE" {
                        return Ok(());
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = socket_path;

    open_url_in_remote_browser(url, remote_browser, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_urls_and_rejects_unsafe_schemes() {
        assert!(is_valid_http_url("https://example.com/path?a=1&b=2#frag"));
        assert!(is_valid_http_url("http://127.0.0.1:8080/callback"));
        assert!(is_valid_http_url("http://[::1]:3000/"));
        assert!(!is_valid_http_url("file:///etc/passwd"));
        assert!(!is_valid_http_url("javascript:alert(1)"));
        assert!(!is_valid_http_url("https://example.com/\nwhoami"));
        assert!(!is_valid_http_url("https://"));
    }

    #[test]
    fn extracts_host_with_ports_userinfo_and_ipv6() {
        assert_eq!(
            extract_url_host("https://user:pass@Example.COM:8443/a"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_url_host("http://[::1]:9000/test"),
            Some("::1".to_string())
        );
    }

    #[test]
    fn routes_loopback_and_configured_domains_remotely() {
        let rules = vec![
            "intranet.corp".to_string(),
            "*.dev.internal".to_string(),
            ".legacy.local".to_string(),
        ];
        // Loopback always stays remote.
        assert!(should_open_remotely("http://localhost:3000/oauth", &rules));
        assert!(should_open_remotely("http://app.localhost/login", &rules));
        assert!(should_open_remotely("http://127.0.0.1:8080/cb", &rules));
        assert!(should_open_remotely("http://[::1]:5173/", &rules));
        // Configured rules stay remote.
        assert!(should_open_remotely("https://intranet.corp/wiki", &rules));
        assert!(should_open_remotely("https://git.dev.internal/pr/1", &rules));
        assert!(should_open_remotely("https://dev.internal/", &rules));
        assert!(should_open_remotely("http://nas.legacy.local/", &rules));
        // Regular public URLs forward to the local browser.
        assert!(!should_open_remotely("https://github.com/stkevintan/seam", &rules));
        assert!(!should_open_remotely("https://notintranet.corp/", &rules));
    }

    #[test]
    fn reconnect_unregister_old_session_does_not_clear_new_session_and_resets_enabled() {
        let hub = UrlForwardHub::new(UrlRoutingConfig::default());
        let (old_id, _old_rx) = hub.register_session();
        hub.set_client_enabled(false);
        assert!(!hub.try_forward_to_client("https://example.com"));

        // New session registers before old session drops: client_enabled resets to true.
        let (new_id, new_rx) = hub.register_session();
        assert_ne!(old_id, new_id);
        hub.unregister_session(old_id);

        assert!(hub.try_forward_to_client("https://example.com/new"));
        assert_eq!(new_rx.try_recv().ok().as_deref(), Some("https://example.com/new"));

        // Unregistering the active session clears forwarding.
        hub.unregister_session(new_id);
        assert!(!hub.try_forward_to_client("https://example.com/after"));
    }
}
