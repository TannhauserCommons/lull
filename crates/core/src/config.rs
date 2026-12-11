//! Settings from `LULL_*` environment variables, optionally preloaded from the file named by
//! `LULL_CONFIG` (`KEY=value` lines; the environment wins). Every key is documented in
//! `deploy/.env.example`. Unknown `LULL_*` keys are an error, so a typo never passes silently.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Base URL the browser uses to reach lull; needed for the Last.fm auth callback.
    pub public_url: Option<String>,
    /// Fixes the code that pairs the first device; without it the hub prints a random one while
    /// no device is paired (ADR-0002).
    pub setup_code: Option<Secret>,
    /// Irreplaceable state: the SQLite database.
    pub data_dir: PathBuf,
    pub log: String,
    pub soulseek: Soulseek,
    pub cache: Cache,
    pub jellyfin: Option<Jellyfin>,
    pub library: Library,
    pub lastfm: Option<LastFm>,
    pub discovery: Discovery,
    pub youtube: Youtube,
    /// The listener's own Winamp skins for Classic mode (`.wsz` files, in any subfolder), read
    /// only. Unset: Classic offers the Winamp Skin Museum and the device's own files alone.
    pub skins_dir: Option<PathBuf>,
    /// The room endpoint listen-along rooms go through (`LULL_ROOM_RELAY`, ADR-0106): an https origin, or a loopback
    /// http one for tests. Unset: no room can be opened or joined.
    pub room_relay: Option<String>,
    /// A Tor SOCKS5 proxy (`host:port`, `LULL_ROOM_PROXY`) that carries this hub's room traffic and nothing else.
    /// Unset: rooms go out directly and the endpoint sees the hub's own address.
    pub room_proxy: Option<String>,
    /// The switches that are on (`LULL_FLAGS`, ADR-0096); all are off by default.
    pub flags: crate::flags::Flags,
    /// A paired device may update this hub (ADR-0090; the Linux package and the image). `LULL_SELF_UPDATE=off`
    /// keeps it on the version installed, as a pinned image tag means to.
    pub self_update: bool,
    /// The hub kit this process runs from (ADR-0090), set by the launcher that started it.
    pub kit: Option<PathBuf>,
    /// How the hub was installed, when the launcher runs a kit for it (`LULL_INSTALL`); else the build says.
    pub install: Option<crate::build::Install>,
}

/// The programs YouTube needs (docs/context/youtube.md). The image and the desktop app ship both,
/// pinned; elsewhere they are looked up on `PATH`.
#[derive(Debug, Clone)]
pub struct Youtube {
    /// The pinned yt-dlp. A newer one the hub fetched itself (Settings › Sources › YouTube) is
    /// kept in the data folder and wins while it works.
    pub ytdlp: PathBuf,
    /// The JavaScript runtime yt-dlp needs for YouTube.
    pub deno: PathBuf,
    /// An AcoustID application key: songs no catalog has a preview of are then looked up there
    /// when a YouTube copy's sound is checked (ADR-0016). Unset: that step is skipped.
    pub acoustid_key: Option<Secret>,
    /// The listener's own AcoustID user key: with Settings › Sources › YouTube › "Contribute to
    /// AcoustID" on, confirmed songs AcoustID didn't know are submitted under it.
    pub acoustid_user_key: Option<Secret>,
}

#[derive(Debug, Clone)]
pub struct Soulseek {
    pub slskd_url: String,
    pub slskd_api_key: Secret,
    /// slskd's download directory as lull sees it; incomplete files are read from here while they grow.
    pub transfers_dir: PathBuf,
    /// Lowercase extensions, most preferred first.
    pub preferred_formats: Vec<String>,
    pub share: Share,
    /// The `slskd.yml` lull owns when it runs this slskd (the desktop app's sidecar): lull writes
    /// the Soulseek account into it. Unset: the account is configured where slskd runs.
    pub config_file: Option<PathBuf>,
    /// The slskd program the hub starts itself (the Linux package, ADR-0090). Unset: slskd runs
    /// elsewhere and `slskd_url` reaches it.
    pub program: Option<PathBuf>,
    /// The Soulseek account, only ever set with `config_file` (ADR-0002).
    pub account: Option<SoulseekAccount>,
    /// slskd's own web login. slskd lets a web session restart it, never an API key, so lull
    /// needs this only to restart an slskd stuck mid-transition (docs/context/soulseek.md).
    pub web_login: Option<SlskdWebLogin>,
}

#[derive(Debug, Clone)]
pub struct SlskdWebLogin {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoulseekAccount {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Share {
    /// Share the saved music library read-only (Soulseek etiquette expects sharing).
    Library,
    None,
}

#[derive(Debug, Clone)]
pub struct Cache {
    /// Upper bound for streamed-but-unsaved audio; the oldest unused files are evicted first.
    pub max_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Jellyfin {
    pub url: String,
    pub api_key: Secret,
    /// Jellyfin user whose library and playback state lull uses; the first admin when unset.
    pub user: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Library {
    /// Where the saved library comes from (ADR-0003).
    pub mode: LibraryMode,
    /// The music folder as lull sees it: indexed in folder mode, Jellyfin's music library in
    /// Jellyfin mode. Saved files are written here in both.
    pub music_dir: PathBuf,
    /// Path template for saved files, relative to `music_dir`.
    pub naming: String,
}

/// `LULL_LIBRARY`: `jellyfin` when Jellyfin is configured, else `folder`, unless set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryMode {
    Folder,
    Jellyfin,
}

impl LibraryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            LibraryMode::Folder => "folder",
            LibraryMode::Jellyfin => "jellyfin",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LastFm {
    pub api_key: Secret,
    pub api_secret: Secret,
}

impl LastFm {
    /// lull's own Last.fm API account, compiled in from the build environment
    /// (`LULL_LASTFM_API_KEY` and `LULL_LASTFM_API_SECRET` at `cargo build` time), so a
    /// listener just presses Connect. Absent from builds made without them, such as a
    /// contributor's. Settings that name a key override it.
    fn built_in() -> Option<Self> {
        Self::from_build(
            option_env!("LULL_LASTFM_API_KEY"),
            option_env!("LULL_LASTFM_API_SECRET"),
        )
    }

    /// An empty value counts as unset: CI passes an empty variable when a secret is missing.
    fn from_build(key: Option<&str>, secret: Option<&str>) -> Option<Self> {
        let (key, secret) = (key.filter(|k| !k.is_empty())?, secret.filter(|s| !s.is_empty())?);
        Some(LastFm {
            api_key: Secret::new(key),
            api_secret: Secret::new(secret),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Discovery {
    pub listenbrainz_user: Option<String>,
    pub listenbrainz_token: Option<Secret>,
    /// The iTunes storefront catalog search reads where Deezer's catalog is closed (ADR-0008):
    /// two uppercase letters, `US` by default.
    pub catalog_country: String,
}

/// A credential: never printed, never sent to the UI.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is required")]
    Missing(&'static str),
    #[error("{key} is invalid: {reason}")]
    Invalid { key: &'static str, reason: String },
    #[error("{0} and {1} must be set together")]
    Pair(&'static str, &'static str),
    #[error("unknown setting {0} (see deploy/.env.example)")]
    Unknown(String),
    #[error("cannot read config file {path}: {source}")]
    File { path: String, source: std::io::Error },
}

impl Config {
    /// Reads the process environment (and `LULL_CONFIG` if set).
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(env_vars()?)
    }

    pub fn from_vars(vars: BTreeMap<String, String>) -> Result<Self, ConfigError> {
        Self::from_vars_withheld(vars, &BTreeSet::new())
    }

    /// `from_vars`, where the credentials `withheld` names are kept but can't be read now (a locked
    /// keyring, ADR-0091). What needs one waits instead of the hub refusing to start: a pair with a
    /// withheld half is unset, and a Jellyfin library stays Jellyfin, showing what it last read.
    pub fn from_vars_withheld(
        vars: BTreeMap<String, String>,
        withheld: &BTreeSet<String>,
    ) -> Result<Self, ConfigError> {
        let mut v = Vars(vars, withheld);
        let jellyfin = {
            let user = v.opt("LULL_JELLYFIN_USER");
            v.pair("LULL_JELLYFIN_URL", "LULL_JELLYFIN_API_KEY")?
                .map(|(url, key)| Jellyfin {
                    url: url.trim_end_matches('/').to_owned(),
                    api_key: Secret(key),
                    user,
                })
        };
        let mode = match (v.opt("LULL_LIBRARY").as_deref(), &jellyfin) {
            (None, Some(_)) | (Some("jellyfin"), Some(_)) => LibraryMode::Jellyfin,
            (None, None) if v.withheld("LULL_JELLYFIN_API_KEY") => LibraryMode::Jellyfin,
            (None, None) | (Some("folder"), _) => LibraryMode::Folder,
            (Some("jellyfin"), None) if v.withheld("LULL_JELLYFIN_API_KEY") => LibraryMode::Jellyfin,
            (Some("jellyfin"), None) => {
                return Err(invalid(
                    "LULL_LIBRARY",
                    "jellyfin needs LULL_JELLYFIN_URL and LULL_JELLYFIN_API_KEY".into(),
                ));
            }
            (Some(other), _) => return Err(invalid("LULL_LIBRARY", format!("{other:?} is not folder or jellyfin"))),
        };
        let config_file = v.opt("LULL_SLSKD_CONFIG_FILE").map(PathBuf::from);
        let account = v
            .pair("LULL_SOULSEEK_USERNAME", "LULL_SOULSEEK_PASSWORD")?
            .map(|(username, password)| SoulseekAccount {
                username,
                password: Secret(password),
            });
        if account.is_some() && config_file.is_none() {
            return Err(invalid(
                "LULL_SOULSEEK_USERNAME",
                "Soulseek is configured where slskd runs, not in lull".into(),
            ));
        }
        let config = Config {
            listen: v.parse("LULL_LISTEN", "0.0.0.0:8080")?,
            public_url: v.opt("LULL_PUBLIC_URL").map(|u| u.trim_end_matches('/').to_owned()),
            setup_code: v.opt("LULL_SETUP_CODE").map(Secret),
            data_dir: v.or("LULL_DATA_DIR", "/data").into(),
            log: v.or("LULL_LOG", "info"),
            soulseek: Soulseek {
                slskd_url: v.req("LULL_SLSKD_URL")?.trim_end_matches('/').to_owned(),
                slskd_api_key: Secret(v.req("LULL_SLSKD_API_KEY")?),
                transfers_dir: v.or("LULL_TRANSFERS_DIR", "/transfers").into(),
                preferred_formats: v
                    .or("LULL_PREFERRED_FORMATS", "flac,mp3,opus,ogg,m4a")
                    .split(',')
                    .map(|f| f.trim().to_ascii_lowercase())
                    .filter(|f| !f.is_empty())
                    .collect(),
                share: match v.or("LULL_SHARE", "library").as_str() {
                    "library" => Share::Library,
                    "none" => Share::None,
                    other => return Err(invalid("LULL_SHARE", format!("{other:?} is not library or none"))),
                },
                config_file,
                program: v.opt("LULL_SLSKD").map(PathBuf::from),
                account,
                web_login: v
                    .pair("LULL_SLSKD_WEB_USERNAME", "LULL_SLSKD_WEB_PASSWORD")?
                    .map(|(username, password)| SlskdWebLogin {
                        username,
                        password: Secret(password),
                    }),
            },
            cache: Cache {
                max_bytes: {
                    let gb: f64 = v.parse("LULL_CACHE_MAX_GB", "10")?;
                    if gb.is_nan() || gb <= 0.0 {
                        return Err(invalid("LULL_CACHE_MAX_GB", "must be above 0".into()));
                    }
                    (gb * 1_000_000_000.0) as u64
                },
            },
            jellyfin,
            library: Library {
                mode,
                music_dir: v.or("LULL_MUSIC_DIR", "/music").into(),
                naming: v.or(
                    "LULL_NAMING",
                    "{albumartist}/{album} ({year})/{disc}{track:02} - {title}",
                ),
            },
            lastfm: v
                .pair("LULL_LASTFM_API_KEY", "LULL_LASTFM_API_SECRET")?
                .map(|(key, secret)| LastFm {
                    api_key: Secret(key),
                    api_secret: Secret(secret),
                })
                .or_else(LastFm::built_in),
            discovery: Discovery {
                listenbrainz_user: v.opt("LULL_LISTENBRAINZ_USER"),
                listenbrainz_token: v.opt("LULL_LISTENBRAINZ_TOKEN").map(Secret),
                catalog_country: country(v.or("LULL_CATALOG_COUNTRY", "US"))?,
            },
            youtube: Youtube {
                ytdlp: v.or("LULL_YTDLP", "yt-dlp").into(),
                deno: v.or("LULL_DENO", "deno").into(),
                acoustid_key: v.opt("LULL_ACOUSTID_KEY").map(Secret),
                acoustid_user_key: v.opt("LULL_ACOUSTID_USER_KEY").map(Secret),
            },
            skins_dir: v.opt("LULL_SKINS_DIR").map(PathBuf::from),
            room_relay: v.opt("LULL_ROOM_RELAY").map(|u| room_relay(&u)).transpose()?,
            room_proxy: v.opt("LULL_ROOM_PROXY").map(|p| room_proxy(&p)).transpose()?,
            flags: crate::flags::Flags::parse(&v.or("LULL_FLAGS", "")).map_err(|e| invalid("LULL_FLAGS", e))?,
            self_update: match v.or("LULL_SELF_UPDATE", "on").as_str() {
                "on" => true,
                "off" => false,
                other => return Err(invalid("LULL_SELF_UPDATE", format!("{other:?} is not on or off"))),
            },
            kit: v.opt("LULL_KIT").map(PathBuf::from),
            install: match v.opt("LULL_INSTALL") {
                None => None,
                Some(name) => Some(
                    crate::build::Install::parse(&name)
                        .ok_or_else(|| invalid("LULL_INSTALL", format!("{name:?} is not an install")))?,
                ),
            },
        };
        match v.0.into_keys().next() {
            Some(unknown) => Err(ConfigError::Unknown(unknown)),
            None => Ok(config),
        }
    }
}

/// The `LULL_*` settings from `LULL_CONFIG` (if set) and the process environment, which wins.
/// The hub merges these over the settings stored in the app (`settings::merge`).
pub fn env_vars() -> Result<BTreeMap<String, String>, ConfigError> {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(path) = std::env::var("LULL_CONFIG") {
        let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::File { path, source })?;
        // The deploy kit's env file also holds settings for compose and slskd; only
        // `LULL_*` lines are lull's, as with the environment.
        vars.extend(parse_env_file(&text).filter(|(k, _)| k.starts_with("LULL_")));
    }
    vars.extend(std::env::vars().filter(|(k, _)| k.starts_with("LULL_")));
    vars.remove("LULL_CONFIG");
    Ok(vars)
}

/// The file `LULL_CONFIG` names: where it is, the `LULL_*` keys it sets, and whether anyone but its owner
/// (and the owner's group) can read it. ADR-0091: Settings says a secret set there is set there, and warns
/// when others can read it; lull never changes the admin's file itself.
pub struct ConfigFile {
    pub path: PathBuf,
    pub keys: BTreeSet<String>,
    /// Readable by every user of the computer (Unix "other" bits). Always false on Windows, whose
    /// folders' ACLs decide.
    pub readable_by_others: bool,
}

pub fn config_file() -> Option<ConfigFile> {
    let path = PathBuf::from(std::env::var("LULL_CONFIG").ok()?);
    let text = std::fs::read_to_string(&path).ok()?;
    let keys = parse_env_file(&text)
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("LULL_"))
        .collect();
    #[cfg(unix)]
    let readable_by_others = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o004 != 0)
    };
    #[cfg(not(unix))]
    let readable_by_others = false;
    Some(ConfigFile {
        path,
        keys,
        readable_by_others,
    })
}

/// An ISO 3166 country code ("us" → "US").
fn country(code: String) -> Result<String, ConfigError> {
    let code = code.trim().to_ascii_uppercase();
    if code.len() == 2 && code.bytes().all(|b| b.is_ascii_uppercase()) {
        Ok(code)
    } else {
        Err(invalid(
            "LULL_CATALOG_COUNTRY",
            format!("{code:?} is not a two-letter country code such as US or GB"),
        ))
    }
}

/// The room endpoint's origin: https, or http on this computer for tests. Only an origin: a path, query or login in
/// it would reach the bridge's requests (ADR-0106).
fn room_relay(url: &str) -> Result<String, ConfigError> {
    let bad = |why: &str| invalid("LULL_ROOM_RELAY", format!("{url:?} {why}"));
    let parsed = url::Url::parse(url.trim()).map_err(|_| bad("is not an address"))?;
    let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && local) {
        return Err(bad("must be an https address"));
    }
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(bad("must be an origin only: no login, path, query or fragment"));
    }
    Ok(parsed.origin().ascii_serialization())
}

/// The room proxy's address: a host (name, IPv4 or bracketed IPv6) and a port, nothing else. A scheme, login or path
/// would be read as part of the address, and a proxy that answers on a guessed port would hide a typo.
fn room_proxy(address: &str) -> Result<String, ConfigError> {
    let bad = |why: &str| invalid("LULL_ROOM_PROXY", format!("{address:?} {why}"));
    let address = address.trim();
    if address.contains("://") {
        return Err(bad("must be host:port, without a scheme"));
    }
    let parsed = url::Url::parse(&format!("socks5h://{address}")).map_err(|_| bad("is not a host:port address"))?;
    let (Some(host), Some(port)) = (parsed.host_str(), parsed.port()) else {
        return Err(bad("must be host:port, with a port"));
    };
    if port == 0
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(bad("must be host:port only, with a port from 1 to 65535"));
    }
    Ok(format!("{}:{port}", host.to_ascii_lowercase()))
}

fn invalid(key: &'static str, reason: String) -> ConfigError {
    ConfigError::Invalid { key, reason }
}

/// `KEY=value` lines; blank lines and `#` comments are skipped, surrounding quotes removed.
fn parse_env_file(text: &str) -> impl Iterator<Item = (String, String)> + '_ {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (k, v) = line.split_once('=')?;
        let v = v.trim();
        let v = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(v);
        Some((k.trim().to_owned(), v.to_owned()))
    })
}

/// Settings not yet consumed; whatever is left at the end is unknown.
struct Vars<'a>(BTreeMap<String, String>, &'a BTreeSet<String>);

impl Vars<'_> {
    fn opt(&mut self, key: &str) -> Option<String> {
        self.0.remove(key).filter(|v| !v.is_empty())
    }
    fn or(&mut self, key: &str, default: &str) -> String {
        self.opt(key).unwrap_or_else(|| default.to_owned())
    }
    fn req(&mut self, key: &'static str) -> Result<String, ConfigError> {
        self.opt(key).ok_or(ConfigError::Missing(key))
    }
    fn parse<T: std::str::FromStr>(&mut self, key: &'static str, default: &str) -> Result<T, ConfigError>
    where
        T::Err: fmt::Display,
    {
        let raw = self.or(key, default);
        raw.parse().map_err(|e: T::Err| invalid(key, e.to_string()))
    }
    fn withheld(&self, key: &str) -> bool {
        self.1.contains(key)
    }
    fn pair(&mut self, a: &'static str, b: &'static str) -> Result<Option<(String, String)>, ConfigError> {
        if self.withheld(a) || self.withheld(b) {
            self.0.remove(a);
            self.0.remove(b);
            return Ok(None);
        }
        match (self.opt(a), self.opt(b)) {
            (Some(x), Some(y)) => Ok(Some((x, y))),
            (None, None) => Ok(None),
            _ => Err(ConfigError::Pair(a, b)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        [("LULL_SLSKD_URL", "http://slskd:5030"), ("LULL_SLSKD_API_KEY", "k")]
            .iter()
            .chain(extra)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_built_in_last_fm_key_needs_both_halves_and_settings_override_it() {
        assert!(LastFm::from_build(Some("k"), Some("s")).is_some());
        for (key, secret) in [
            (None, None),
            (Some("k"), None),
            (Some(""), Some("s")),
            (Some("k"), Some("")),
        ] {
            assert!(LastFm::from_build(key, secret).is_none(), "{key:?} {secret:?}");
        }
        let config = Config::from_vars(vars(&[
            ("LULL_LASTFM_API_KEY", "mine"),
            ("LULL_LASTFM_API_SECRET", "mine-s"),
        ]));
        assert_eq!(
            config
                .ok()
                .and_then(|c| c.lastfm)
                .map(|l| l.api_key.expose().to_owned()),
            Some("mine".to_owned())
        );
    }

    #[test]
    fn rejects_what_would_otherwise_pass_silently() {
        for (extra, ok) in [
            (&[][..], true),
            (&[("LULL_CAHCE_MAX_GB", "5")][..], false),
            (&[("LULL_JELLYFIN_URL", "http://jf")][..], false),
            (&[("LULL_SHARE", "everything")][..], false),
            (&[("LULL_CACHE_MAX_GB", "0")][..], false),
            (&[("LULL_LIBRARY", "jellyfin")][..], false),
            (&[("LULL_LIBRARY", "navidrome")][..], false),
            (
                &[("LULL_SOULSEEK_USERNAME", "me"), ("LULL_SOULSEEK_PASSWORD", "pw")][..],
                false,
            ),
            (
                &[
                    ("LULL_SLSKD_CONFIG_FILE", "/app/slskd.yml"),
                    ("LULL_SOULSEEK_USERNAME", "me"),
                    ("LULL_SOULSEEK_PASSWORD", "pw"),
                ][..],
                true,
            ),
        ] {
            assert_eq!(Config::from_vars(vars(extra)).is_ok(), ok, "{extra:?}");
        }
    }

    #[test]
    fn the_room_endpoint_is_an_https_origin_and_nothing_more() {
        for (value, origin) in [
            ("https://rooms.example.org", Some("https://rooms.example.org")),
            ("https://rooms.example.org/", Some("https://rooms.example.org")),
            ("http://127.0.0.1:8099", Some("http://127.0.0.1:8099")),
            ("http://rooms.example.org", None),
            ("https://rooms.example.org/base", None),
            ("https://me:pw@rooms.example.org", None),
            ("https://rooms.example.org/?k=v", None),
            ("rooms.example.org", None),
        ] {
            let config = Config::from_vars(vars(&[("LULL_ROOM_RELAY", value)]));
            assert_eq!(config.ok().and_then(|c| c.room_relay).as_deref(), origin, "{value}");
        }
        assert!(Config::from_vars(vars(&[])).is_ok_and(|c| c.room_relay.is_none()));
    }

    #[test]
    fn the_room_proxy_is_a_host_and_a_port_and_nothing_more() {
        for (value, address) in [
            ("127.0.0.1:9050", Some("127.0.0.1:9050")),
            (" tor:9050 ", Some("tor:9050")),
            ("Tor.Internal:9150", Some("tor.internal:9150")),
            ("[::1]:9050", Some("[::1]:9050")),
            ("127.0.0.1", None),
            ("127.0.0.1:0", None),
            ("127.0.0.1:99999", None),
            ("socks5h://127.0.0.1:9050", None),
            ("user:pw@127.0.0.1:9050", None),
            ("127.0.0.1:9050/path", None),
            ("127.0.0.1:9050?x=1", None),
            ("tor host:9050", None),
            (":9050", None),
        ] {
            let config = Config::from_vars(vars(&[("LULL_ROOM_PROXY", value)]));
            assert_eq!(config.ok().and_then(|c| c.room_proxy).as_deref(), address, "{value}");
        }
        assert!(Config::from_vars(vars(&[])).is_ok_and(|c| c.room_proxy.is_none()));
    }

    #[test]
    fn library_mode_follows_jellyfin_unless_set() -> Result<(), ConfigError> {
        let jf = [("LULL_JELLYFIN_URL", "http://jf"), ("LULL_JELLYFIN_API_KEY", "k")];
        let mode = |extra: &[(&str, &str)]| Config::from_vars(vars(extra)).map(|c| c.library.mode);
        assert_eq!(mode(&[])?, LibraryMode::Folder);
        assert_eq!(mode(&jf)?, LibraryMode::Jellyfin);
        assert_eq!(mode(&[jf[0], jf[1], ("LULL_LIBRARY", "folder")])?, LibraryMode::Folder);
        Ok(())
    }
}
