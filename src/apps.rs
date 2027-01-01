//! Discovery and launching of remote XDG `.desktop` GUI applications.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use wlcast_proto::AppEntry;

#[derive(Debug, Clone)]
pub struct DesktopApp {
    pub entry: AppEntry,
    pub exec_args: Vec<String>,
    pub working_dir: Option<PathBuf>,
}

/// Standard XDG directories searched in priority order (first occurrence of a desktop ID wins).
fn desktop_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_home.is_empty() {
            dirs.push(PathBuf::from(xdg_home).join("applications"));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            dirs.push(PathBuf::from(home).join(".local/share/applications"));
        }
    }

    let xdg_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for part in xdg_dirs.split(':') {
        if !part.is_empty() {
            dirs.push(PathBuf::from(part).join("applications"));
        }
    }

    for extra in [
        "/var/lib/flatpak/exports/share/applications",
        "/var/lib/snapd/desktop/applications",
    ] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

/// Scan standard XDG `.desktop` directories and return launchable GUI applications sorted by name.
pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    scan_desktop_apps_in_dirs(&desktop_search_dirs())
}

pub fn scan_desktop_apps_in_dirs(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = HashSet::new();
    let mut apps = Vec::new();

    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let id = file_name.to_string();
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(app) = parse_desktop_entry(&id, &content) {
                apps.push(app);
            }
        }
    }

    apps.sort_by(|a, b| {
        a.entry
            .name
            .to_lowercase()
            .cmp(&b.entry.name.to_lowercase())
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    apps
}

/// Parse a single `.desktop` file's `[Desktop Entry]` section into a launchable GUI `DesktopApp`.
pub fn parse_desktop_entry(id: &str, content: &str) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut fields: HashMap<String, String> = HashMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            fields.entry(key).or_insert(val);
        }
    }

    if fields.get("Type").map(|s| s.as_str()) != Some("Application") {
        return None;
    }
    if fields
        .get("NoDisplay")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if fields
        .get("Hidden")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    if fields
        .get("Terminal")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return None;
    }

    let name = fields.get("Name")?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let exec_raw = fields.get("Exec")?.trim();
    let exec_args = parse_desktop_exec(exec_raw, &name);
    if exec_args.is_empty() {
        return None;
    }

    if let Some(try_exec) = fields.get("TryExec").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !executable_exists(try_exec) {
            return None;
        }
    }

    let generic_name = fields
        .get("GenericName")
        .or_else(|| fields.get("Comment"))
        .cloned()
        .unwrap_or_default();
    let categories = fields.get("Categories").cloned().unwrap_or_default();
    let working_dir = fields
        .get("Path")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    Some(DesktopApp {
        entry: AppEntry {
            id: id.to_string(),
            name,
            generic_name,
            categories,
        },
        exec_args,
        working_dir,
    })
}

fn executable_exists(bin: &str) -> bool {
    let p = Path::new(bin);
    if p.is_absolute() {
        return p.is_file();
    }
    let Ok(path_var) = std::env::var("PATH") else {
        return true;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

/// Tokenize an XDG `Exec=` command line, unquoting strings and stripping `%u/%U/%f/%F/%i/%k` field codes.
pub fn parse_desktop_exec(exec: &str, app_name: &str) -> Vec<String> {
    let mut raw_tokens = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut chars = exec.chars().peekable();

    while let Some(c) = chars.next() {
        if in_double {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == '"' {
                in_double = false;
            } else {
                cur.push(c);
            }
        } else if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '"' => in_double = true,
                '\'' => in_single = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        raw_tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            }
        }
    }
    if !cur.is_empty() {
        raw_tokens.push(cur);
    }

    let mut out = Vec::with_capacity(raw_tokens.len());
    for tok in raw_tokens {
        let mut expanded = String::with_capacity(tok.len());
        let mut it = tok.chars().peekable();
        let mut only_dropped_code = true;
        while let Some(c) = it.next() {
            if c == '%' {
                match it.next() {
                    Some('%') => {
                        expanded.push('%');
                        only_dropped_code = false;
                    }
                    Some('c') => {
                        expanded.push_str(app_name);
                        only_dropped_code = false;
                    }
                    // File/URL/icon/deprecated field codes are omitted when launching without arguments.
                    Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'k' | 'v' | 'm') => {}
                    Some(other) => {
                        expanded.push('%');
                        expanded.push(other);
                        only_dropped_code = false;
                    }
                    None => {
                        expanded.push('%');
                        only_dropped_code = false;
                    }
                }
            } else {
                expanded.push(c);
                only_dropped_code = false;
            }
        }
        if !expanded.is_empty() || !only_dropped_code {
            out.push(expanded);
        }
    }
    out
}

/// Standard XDG icon search directories in priority order.
fn icon_search_dirs() -> Vec<PathBuf> {
    let mut base_dirs = Vec::new();
    if let Ok(xdg_home) = std::env::var("XDG_DATA_HOME") {
        if !xdg_home.is_empty() {
            base_dirs.push(PathBuf::from(xdg_home));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            base_dirs.push(PathBuf::from(home).join(".local/share"));
        }
    }
    let xdg_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for part in xdg_dirs.split(':') {
        if !part.is_empty() {
            base_dirs.push(PathBuf::from(part));
        }
    }

    let mut dirs = Vec::new();
    for base in &base_dirs {
        for size in ["64x64", "48x48", "128x128", "32x32", "256x256"] {
            dirs.push(base.join("icons/hicolor").join(size).join("apps"));
        }
        dirs.push(base.join("pixmaps"));
    }
    for extra in [
        "/var/lib/flatpak/exports/share/icons/hicolor/64x64/apps",
        "/var/lib/flatpak/exports/share/icons/hicolor/128x128/apps",
        "/usr/share/pixmaps",
    ] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn find_icon_name_in_desktop_dirs(app_id: &str, desktop_dirs: &[PathBuf]) -> Option<String> {
    let needle = app_id.trim();
    if needle.is_empty() {
        return None;
    }
    let needle_lower = needle.to_lowercase();
    let candidate_file = if needle.ends_with(".desktop") {
        needle.to_string()
    } else {
        format!("{needle}.desktop")
    };
    let candidate_lower = candidate_file.to_lowercase();

    let extract_icon = |content: &str| -> Option<String> {
        let mut in_entry = false;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_entry {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "Icon" {
                    let val = v.trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
        None
    };

    // Fast path: exact `<app_id>.desktop` file match.
    for dir in desktop_dirs {
        let exact = dir.join(&candidate_file);
        if let Ok(content) = std::fs::read_to_string(&exact) {
            if let Some(icon) = extract_icon(&content) {
                return Some(icon);
            }
        }
    }

    // Fallback: case-insensitive filename or StartupWMClass match.
    for dir in desktop_dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let fname_match = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_lowercase() == candidate_lower);
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if fname_match {
                if let Some(icon) = extract_icon(&content) {
                    return Some(icon);
                }
            }
            let mut in_entry = false;
            let mut wm_class_match = false;
            let mut icon_val = None;
            for raw_line in content.lines() {
                let line = raw_line.trim();
                if line.starts_with('[') && line.ends_with(']') {
                    in_entry = line == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k == "StartupWMClass" && v.to_lowercase() == needle_lower {
                        wm_class_match = true;
                    } else if k == "Icon" && !v.is_empty() && icon_val.is_none() {
                        icon_val = Some(v.to_string());
                    }
                }
            }
            if wm_class_match {
                if let Some(icon) = icon_val {
                    return Some(icon);
                }
            }
        }
    }
    None
}

/// Decode a PNG icon file into tightly packed RGBA8888, downscaling to at most 64x64.
pub fn decode_png_icon_rgba(path: &Path) -> Option<(u16, u16, Vec<u8>)> {
    const MAX_OUT: usize = 64;
    const MAX_IN: usize = 1024;

    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size();
    if buf_size > MAX_IN * MAX_IN * 4 {
        return None;
    }
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    let w = info.width as usize;
    let h = info.height as usize;
    if w == 0 || h == 0 || w > MAX_IN || h > MAX_IN {
        return None;
    }
    let raw = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in raw.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in raw.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w * h * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 0xFF]);
            }
            out
        }
        _ => return None,
    };
    if rgba.len() < w * h * 4 {
        return None;
    }

    if w <= MAX_OUT && h <= MAX_OUT {
        return Some((w as u16, h as u16, rgba));
    }
    let (out_w, out_h) = if w >= h {
        (MAX_OUT, (h * MAX_OUT / w).max(1))
    } else {
        ((w * MAX_OUT / h).max(1), MAX_OUT)
    };
    let mut scaled = Vec::with_capacity(out_w * out_h * 4);
    for dy in 0..out_h {
        let sy = (dy * h / out_h).min(h - 1);
        for dx in 0..out_w {
            let sx = (dx * w / out_w).min(w - 1);
            let off = (sy * w + sx) * 4;
            scaled.extend_from_slice(&rgba[off..off + 4]);
        }
    }
    Some((out_w as u16, out_h as u16, scaled))
}

/// Resolve an XDG `app_id` (from `xdg_toplevel.set_app_id` or `WM_CLASS`) to an RGBA8888 icon
/// (<= 64x64) by consulting `.desktop` `Icon=` entries and standard XDG icon theme PNGs.
pub fn resolve_app_icon_rgba(app_id: &str) -> Option<(u16, u16, Vec<u8>)> {
    resolve_app_icon_rgba_in_dirs(app_id, &desktop_search_dirs(), &icon_search_dirs())
}

pub fn resolve_app_icon_rgba_in_dirs(
    app_id: &str,
    desktop_dirs: &[PathBuf],
    icon_dirs: &[PathBuf],
) -> Option<(u16, u16, Vec<u8>)> {
    let icon_key = find_icon_name_in_desktop_dirs(app_id, desktop_dirs)
        .unwrap_or_else(|| app_id.trim().to_string());
    if icon_key.is_empty() {
        return None;
    }

    let p = Path::new(&icon_key);
    if p.is_absolute() {
        if p.is_file() {
            return decode_png_icon_rgba(p);
        }
        return None;
    }

    let base_name = icon_key.strip_suffix(".png").unwrap_or(&icon_key);
    let candidates = [
        format!("{base_name}.png"),
        format!("{}.png", base_name.to_lowercase()),
    ];
    for dir in icon_dirs {
        for cand in &candidates {
            let path = dir.join(cand);
            if path.is_file() {
                if let Some(decoded) = decode_png_icon_rgba(&path) {
                    return Some(decoded);
                }
            }
        }
    }
    None
}

/// Spawn a discovered `DesktopApp` detached with the session's display/URL-forwarding environment.
pub fn launch_desktop_app(app: &DesktopApp, env_overrides: &[(&str, String)]) -> Result<(), String> {
    let (program, args) = app
        .exec_args
        .split_first()
        .ok_or_else(|| format!("desktop app '{}' has empty Exec", app.entry.id))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ref dir) = app.working_dir {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch '{}' ({program}): {e}", app.entry.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_desktop_exec_strips_field_codes_and_unquotes() {
        assert_eq!(
            parse_desktop_exec(r#""/opt/google/chrome/chrome" --new-window %U"#, "Chrome"),
            vec!["/opt/google/chrome/chrome", "--new-window"]
        );
        assert_eq!(
            parse_desktop_exec("firefox --name %c --percent 100%% %u", "Firefox"),
            vec!["firefox", "--name", "Firefox", "--percent", "100%"]
        );
    }

    #[test]
    fn parse_desktop_entry_filters_hidden_and_terminal_apps() {
        let gui = r#"
[Desktop Entry]
Type=Application
Name=Firefox Web Browser
GenericName=Web Browser
Categories=Network;WebBrowser;
Exec=firefox %u
"#;
        let parsed = parse_desktop_entry("firefox.desktop", gui).expect("gui app should parse");
        assert_eq!(parsed.entry.id, "firefox.desktop");
        assert_eq!(parsed.entry.name, "Firefox Web Browser");
        assert_eq!(parsed.exec_args, vec!["firefox"]);

        let hidden = "[Desktop Entry]\nType=Application\nName=Helper\nExec=/bin/true\nNoDisplay=true\n";
        assert!(parse_desktop_entry("helper.desktop", hidden).is_none());

        let term = "[Desktop Entry]\nType=Application\nName=htop\nExec=htop\nTerminal=true\n";
        assert!(parse_desktop_entry("htop.desktop", term).is_none());
    }

    #[test]
    fn resolve_app_icon_rgba_finds_desktop_icon_and_downscales_png() {
        let base = std::env::temp_dir().join(format!("seam-apps-icon-test-{}", std::process::id()));
        let apps_dir = base.join("applications");
        let icons_dir = base.join("icons");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::create_dir_all(&icons_dir).unwrap();

        // Write a 128x64 red PNG icon (should downscale to 64x32 preserving aspect ratio).
        let png_path = icons_dir.join("demo-icon.png");
        {
            let file = std::fs::File::create(&png_path).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), 128, 64);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut pixels = Vec::with_capacity(128 * 64 * 4);
            for _ in 0..(128 * 64) {
                pixels.extend_from_slice(&[0xEE, 0x22, 0x11, 0xFF]);
            }
            writer.write_image_data(&pixels).unwrap();
        }

        std::fs::write(
            apps_dir.join("org.example.Demo.desktop"),
            "[Desktop Entry]\nType=Application\nName=Demo\nStartupWMClass=DemoClass\nIcon=demo-icon\nExec=/bin/true\n",
        )
        .unwrap();

        let (w, h, rgba) =
            resolve_app_icon_rgba_in_dirs("org.example.Demo", &[apps_dir.clone()], &[icons_dir.clone()])
                .expect("exact desktop app_id should resolve icon");
        assert_eq!((w, h), (64, 32));
        assert_eq!(rgba.len(), 64 * 32 * 4);
        assert_eq!(&rgba[..4], &[0xEE, 0x22, 0x11, 0xFF]);

        // Also match via StartupWMClass (case-insensitive).
        let (w2, h2, _) =
            resolve_app_icon_rgba_in_dirs("democlass", &[apps_dir], &[icons_dir])
                .expect("StartupWMClass fallback should resolve icon");
        assert_eq!((w2, h2), (64, 32));

        let _ = std::fs::remove_dir_all(&base);
    }
}
