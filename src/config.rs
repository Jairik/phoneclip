//! Defaults < config file < command line.
//!
//! The config file is parsed by a ~60 line TOML-subset reader (sections,
//! `key = value`, strings, integers, booleans, comments), which covers every
//! setting phoneclip has without pulling serde + toml into the binary.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::imaging::OutputFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrMode {
    Window,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Charcoal,
    Light,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub timeout: Duration,
    pub port: u16,
    pub interface: Option<String>,
    pub bind: Option<IpAddr>,
    pub advertise: Option<String>,
    pub tailscale_only: bool,
    pub max_upload_mb: u64,
    pub preview: bool,
    pub multiple: bool,
    pub preserve_quality: bool,
    /// Longest side when `preserve_quality = false`.
    pub max_dimension: u32,
    pub max_megapixels: u64,
    pub clipboard_format: OutputFormat,
    pub notifications: bool,
    pub qr_mode: QrMode,
    pub theme: Theme,
    pub accent: Option<u32>,
    pub verbose: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            timeout: Duration::from_secs(60),
            port: 0,
            interface: None,
            bind: None,
            advertise: None,
            tailscale_only: false,
            max_upload_mb: 25,
            preview: false,
            multiple: false,
            preserve_quality: true,
            max_dimension: 2560,
            max_megapixels: 50,
            clipboard_format: OutputFormat::Png,
            notifications: true,
            qr_mode: QrMode::Window,
            theme: Theme::Charcoal,
            accent: None,
            verbose: false,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Run(Config),
    Doctor(Config),
    Help,
    Version,
}

pub const HELP: &str = "\
phoneclip - take a photo on your phone, paste it on your desktop

USAGE:
    phoneclip [OPTIONS]          start a capture session (shows a QR code)
    phoneclip doctor [OPTIONS]   check dependencies, network and config

OPTIONS:
    -t, --timeout <DUR>        session lifetime, e.g. 60, 90s, 2m   [default: 60s]
    -p, --port <PORT>          listening port, 0 = automatic        [default: 0]
    -i, --interface <NAME>     network interface to use (e.g. wlan0, tailscale0)
    -b, --bind <ADDR>          exact IP address to listen on
        --advertise <HOST>     host name/IP to put in the QR code (default: bind address)
        --tailscale            only use a Tailscale interface
        --terminal             print the QR code in the terminal instead of a window
        --window               force the QR window
        --preview              confirm each photo on the phone before sending
        --multi                accept several images until the session expires
        --format <png|original>  clipboard format for JPEG/WebP uploads [default: png]
        --max-upload-mb <N>    reject larger uploads                [default: 25]
        --resize <PX>          downscale so the longest side is at most PX
        --no-notify            no desktop notifications
    -c, --config <PATH>        config file [default: $XDG_CONFIG_HOME/phoneclip/config.toml]
    -v, --verbose              diagnostic logging to stderr
    -V, --version              print version
    -h, --help                 print this help

EXIT STATUS:
    0 image copied, 1 error, 3 session expired, 4 cancelled, 5 already running
";

pub fn default_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("phoneclip").join("config.toml"))
}

/// Parse a duration: plain seconds, or a number with s/m/h suffix.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last() {
        Some((i, 's')) => (&s[..i], 1),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 'h')) => (&s[..i], 3600),
        _ => (s, 1),
    };
    let n: u64 = num.parse().map_err(|_| format!("invalid duration {s:?}"))?;
    let secs = n.checked_mul(mult).filter(|v| (1..=86_400).contains(v));
    secs.map(Duration::from_secs)
        .ok_or_else(|| format!("duration {s:?} must be between 1s and 24h"))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// Parse the TOML subset into `("section.key", value)` pairs.
pub fn parse_toml(text: &str) -> Result<Vec<(String, Value)>, String> {
    let mut section = String::new();
    let mut out = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let err = |m: &str| format!("line {}: {m}", n + 1);
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix('[') {
            let name = name
                .strip_suffix(']')
                .ok_or_else(|| err("unterminated section header"))?;
            section = name.trim().to_string();
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| err("expected key = value"))?;
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty()
            || !k
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(err("invalid key"));
        }
        let value = if let Some(body) = v.strip_prefix('"') {
            let body = body
                .strip_suffix('"')
                .ok_or_else(|| err("unterminated string"))?;
            Value::Str(unescape(body).ok_or_else(|| err("invalid escape in string"))?)
        } else if let Some(body) = v.strip_prefix('\'') {
            Value::Str(
                body.strip_suffix('\'')
                    .ok_or_else(|| err("unterminated string"))?
                    .to_string(),
            )
        } else if v == "true" || v == "false" {
            Value::Bool(v == "true")
        } else {
            Value::Int(
                v.replace('_', "")
                    .parse()
                    .map_err(|_| err("unsupported value"))?,
            )
        };
        let full = if section.is_empty() {
            k.to_string()
        } else {
            format!("{section}.{k}")
        };
        out.push((full, value));
    }
    Ok(out)
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut prev_backslash = false;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '#') => return &line[..i],
            (None, '"' | '\'') => quote = Some(c),
            (Some('"'), '"') if !prev_backslash => quote = None,
            (Some('\''), '\'') => quote = None,
            _ => {}
        }
        prev_backslash = c == '\\' && !prev_backslash;
    }
    line
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match it.next()? {
            '"' => '"',
            '\\' => '\\',
            'n' => '\n',
            't' => '\t',
            _ => return None,
        });
    }
    Some(out)
}

fn want_str(key: &str, v: Value) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s),
        _ => Err(format!("{key}: expected a string")),
    }
}
fn want_bool(key: &str, v: Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(b),
        _ => Err(format!("{key}: expected true or false")),
    }
}
fn want_int(key: &str, v: Value, min: i64, max: i64) -> Result<i64, String> {
    match v {
        Value::Int(i) if (min..=max).contains(&i) => Ok(i),
        _ => Err(format!(
            "{key}: expected an integer between {min} and {max}"
        )),
    }
}

fn parse_format(s: &str) -> Result<OutputFormat, String> {
    match s {
        "png" => Ok(OutputFormat::Png),
        "original" => Ok(OutputFormat::Original),
        _ => Err(format!(
            "unknown clipboard format {s:?} (expected png or original)"
        )),
    }
}

fn parse_interface(s: String) -> Option<String> {
    (!s.is_empty() && s != "auto").then_some(s)
}

impl Config {
    /// Apply a config file. Unknown keys produce warnings, not errors, so an
    /// older binary keeps working with a newer config file.
    pub fn apply_file(&mut self, text: &str) -> Result<Vec<String>, String> {
        let mut warnings = Vec::new();
        for (key, v) in parse_toml(text)? {
            match key.as_str() {
                "server.timeout_seconds" => {
                    self.timeout = Duration::from_secs(want_int(&key, v, 1, 86_400)? as u64)
                }
                "server.port" => self.port = want_int(&key, v, 0, 65_535)? as u16,
                "server.interface" => self.interface = parse_interface(want_str(&key, v)?),
                "server.bind" => {
                    let s = want_str(&key, v)?;
                    self.bind = if s.is_empty() {
                        None
                    } else {
                        Some(
                            s.parse()
                                .map_err(|_| format!("{key}: invalid IP address {s:?}"))?,
                        )
                    };
                }
                "server.advertise" => {
                    self.advertise = Some(want_str(&key, v)?).filter(|s| !s.is_empty())
                }
                "server.tailscale_only" => self.tailscale_only = want_bool(&key, v)?,
                "server.max_upload_mb" => self.max_upload_mb = want_int(&key, v, 1, 1024)? as u64,
                "capture.preview" => self.preview = want_bool(&key, v)?,
                "capture.multiple" => self.multiple = want_bool(&key, v)?,
                "capture.preserve_quality" => self.preserve_quality = want_bool(&key, v)?,
                "capture.max_dimension" => {
                    self.max_dimension = want_int(&key, v, 64, 16_384)? as u32
                }
                "capture.max_megapixels" => self.max_megapixels = want_int(&key, v, 1, 268)? as u64,
                "capture.clipboard_format" => {
                    self.clipboard_format = parse_format(&want_str(&key, v)?)?
                }
                "desktop.notifications" => self.notifications = want_bool(&key, v)?,
                "desktop.qr_mode" => {
                    self.qr_mode = match want_str(&key, v)?.as_str() {
                        "window" => QrMode::Window,
                        "terminal" => QrMode::Terminal,
                        other => return Err(format!("{key}: unknown mode {other:?}")),
                    }
                }
                "desktop.theme" => {
                    self.theme = match want_str(&key, v)?.as_str() {
                        "charcoal" => Theme::Charcoal,
                        "light" => Theme::Light,
                        other => {
                            return Err(format!(
                                "{key}: unknown theme {other:?} (expected charcoal or light)"
                            ));
                        }
                    }
                }
                "desktop.accent" => {
                    let value = want_str(&key, v)?;
                    let digits = value
                        .strip_prefix('#')
                        .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                        .ok_or_else(|| format!("{key}: expected a color like #6495ED"))?;
                    self.accent = u32::from_str_radix(digits, 16)
                        .ok()
                        .map(|rgb| rgb | 0xFF00_0000);
                }
                _ => warnings.push(format!("unknown config key {key:?} ignored")),
            }
        }
        Ok(warnings)
    }
}

/// Resolve the command line. `read_file` loads the config file (injected for tests).
pub fn resolve(
    args: &[String],
    read_file: impl Fn(&std::path::Path) -> Option<std::io::Result<String>>,
) -> Result<(Command, Vec<String>), String> {
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    let doctor = args.first() == Some(&"doctor");
    if doctor {
        args.remove(0);
    }

    // --config must be known before the file is applied.
    let mut config_path = default_config_path();
    let mut explicit_config = false;
    for w in args.windows(2) {
        if w[0] == "-c" || w[0] == "--config" {
            config_path = Some(PathBuf::from(w[1]));
            explicit_config = true;
        }
    }

    let mut cfg = Config::default();
    let mut warnings = Vec::new();
    if let Some(path) = &config_path {
        match read_file(path) {
            Some(Ok(text)) => {
                warnings = cfg
                    .apply_file(&text)
                    .map_err(|e| format!("{}: {e}", path.display()))?
            }
            Some(Err(e)) if explicit_config || e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("{}: {e}", path.display()));
            }
            _ => {}
        }
    }

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        // Support --flag=value as well as --flag value.
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (arg, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            inline
                .map(str::to_string)
                .or_else(|| it.next().map(str::to_string))
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match flag {
            "-h" | "--help" => return Ok((Command::Help, warnings)),
            "-V" | "--version" => return Ok((Command::Version, warnings)),
            "-t" | "--timeout" => cfg.timeout = parse_duration(&value(flag)?)?,
            "-p" | "--port" => {
                cfg.port = value(flag)?
                    .parse()
                    .map_err(|_| "--port must be 0-65535".to_string())?
            }
            "-i" | "--interface" => cfg.interface = parse_interface(value(flag)?),
            "-b" | "--bind" => {
                let v = value(flag)?;
                cfg.bind = Some(
                    v.parse()
                        .map_err(|_| format!("--bind: invalid IP address {v:?}"))?,
                );
            }
            "--advertise" => cfg.advertise = Some(value(flag)?),
            "--tailscale" => cfg.tailscale_only = true,
            "--terminal" => cfg.qr_mode = QrMode::Terminal,
            "--window" => cfg.qr_mode = QrMode::Window,
            "--preview" => cfg.preview = true,
            "--multi" => cfg.multiple = true,
            "--format" => cfg.clipboard_format = parse_format(&value(flag)?)?,
            "--max-upload-mb" => {
                cfg.max_upload_mb = value(flag)?
                    .parse()
                    .ok()
                    .filter(|n| (1..=1024).contains(n))
                    .ok_or("--max-upload-mb must be 1-1024")?
            }
            "--resize" => {
                cfg.max_dimension = value(flag)?
                    .parse()
                    .ok()
                    .filter(|n| (64..=16_384).contains(n))
                    .ok_or("--resize must be 64-16384")?;
                cfg.preserve_quality = false;
            }
            "--no-notify" => cfg.notifications = false,
            "-c" | "--config" => {
                value(flag)?;
            }
            "-v" | "--verbose" => cfg.verbose = true,
            other => return Err(format!("unknown argument {other:?} (see --help)")),
        }
    }
    Ok((
        if doctor {
            Command::Doctor(cfg)
        } else {
            Command::Run(cfg)
        },
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn run(cli: &str, file: Option<&str>) -> Result<Config, String> {
        let file = file.map(str::to_string);
        match resolve(&args(cli), |_| file.clone().map(Ok))?.0 {
            Command::Run(c) | Command::Doctor(c) => Ok(c),
            other => panic!("unexpected {other:?}"),
        }
    }

    const FILE: &str = r#"
# comment
[server]
timeout_seconds = 120   # trailing comment
port = 8080
interface = "wlan0"
max_upload_mb = 10

[capture]
preview = true
multiple = false
preserve_quality = true

[desktop]
notifications = false
qr_mode = "terminal"
theme = "light"
"#;

    #[test]
    fn defaults_without_file() {
        let c = run("", None).unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.theme, Theme::Charcoal);
    }

    #[test]
    fn file_overrides_defaults() {
        let c = run("", Some(FILE)).unwrap();
        assert_eq!(c.timeout, Duration::from_secs(120));
        assert_eq!(c.port, 8080);
        assert_eq!(c.interface.as_deref(), Some("wlan0"));
        assert_eq!(c.max_upload_mb, 10);
        assert!(c.preview);
        assert!(!c.notifications);
        assert_eq!(c.qr_mode, QrMode::Terminal);
        assert_eq!(c.theme, Theme::Light);
    }

    #[test]
    fn invalid_theme_reports_supported_presets() {
        let error = run("", Some("[desktop]\ntheme = \"blue\"")).unwrap_err();
        assert!(error.contains("desktop.theme"));
        assert!(error.contains("expected charcoal or light"));
    }

    #[test]
    fn accent_accepts_only_hex_rgb() {
        assert_eq!(run("", None).unwrap().accent, None);
        let config = run("", Some("[desktop]\naccent = \"#6495eD\"")).unwrap();
        assert_eq!(config.accent, Some(0xFF64_95ED));
        for value in ["#abc", "#ffgg12", "#-a1234", "6495ed", "#6495edff"] {
            let error = run("", Some(&format!("[desktop]\naccent = \"{value}\""))).unwrap_err();
            assert!(error.contains("desktop.accent"));
        }
    }

    #[test]
    fn cli_overrides_file() {
        let c = run(
            "--timeout 30s --port 0 -i tailscale0 --window --multi",
            Some(FILE),
        )
        .unwrap();
        assert_eq!(c.timeout, Duration::from_secs(30));
        assert_eq!(c.port, 0);
        assert_eq!(c.interface.as_deref(), Some("tailscale0"));
        assert_eq!(c.qr_mode, QrMode::Window);
        assert!(c.multiple);
        assert!(c.preview, "untouched file values survive");
    }

    #[test]
    fn inline_values() {
        let c = run("--timeout=2m --bind=10.1.2.3", None).unwrap();
        assert_eq!(c.timeout, Duration::from_secs(120));
        assert_eq!(c.bind, Some("10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn subcommands_and_flags() {
        let (c, _) = resolve(&args("doctor -v"), |_| None).unwrap();
        assert!(matches!(c, Command::Doctor(Config { verbose: true, .. })));
        assert_eq!(resolve(&args("--help"), |_| None).unwrap().0, Command::Help);
        assert_eq!(resolve(&args("-V"), |_| None).unwrap().0, Command::Version);
        assert!(resolve(&args("--bogus"), |_| None).is_err());
        assert!(resolve(&args("--port"), |_| None).is_err());
        assert!(resolve(&args("--port 70000"), |_| None).is_err());
    }

    #[test]
    fn interface_auto_means_none() {
        let c = run("", Some("[server]\ninterface = \"auto\"")).unwrap();
        assert_eq!(c.interface, None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("0").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("-5s").is_err());
    }

    #[test]
    fn toml_errors_and_warnings() {
        let mut c = Config::default();
        assert!(c.apply_file("[server]\nport = \"x\"").is_err());
        assert!(c.apply_file("[server\n").is_err());
        assert!(c.apply_file("port 8080").is_err());
        let w = c.apply_file("[future]\nthing = 1").unwrap();
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn toml_strings() {
        let v = parse_toml(r#"a = "x # not a comment \" ok" # comment"#).unwrap();
        assert_eq!(v[0].1, Value::Str("x # not a comment \" ok".into()));
        let v = parse_toml("b = 'lit\\eral'").unwrap();
        assert_eq!(v[0].1, Value::Str("lit\\eral".into()));
    }

    #[test]
    fn missing_explicit_config_is_error() {
        let r = resolve(&args("--config /nope.toml"), |_| {
            Some(Err(std::io::ErrorKind::NotFound.into()))
        });
        assert!(r.is_err());
        let r = resolve(&args(""), |_| {
            Some(Err(std::io::ErrorKind::NotFound.into()))
        });
        assert!(r.is_ok());
    }
}
