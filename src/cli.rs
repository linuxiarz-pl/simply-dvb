//! Administration commands: users, access tokens, settings, channels, backups and a
//! health check. They work directly on the database, so they also work when the panel
//! is unreachable (forgotten password, panel locked to the wrong network…).

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde_json::Value;
use simply_dvb::app::Options;
use simply_dvb::auth;
use simply_dvb::db::Db;
use simply_dvb::settings::Settings;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum UserCmd {
    /// List users
    List,
    /// Add a user (password from standard input, or --generate)
    Add {
        name: String,
        /// admin or viewer
        #[arg(long, default_value = "admin")]
        role: String,
        /// Generate a random password and print it
        #[arg(long)]
        generate: bool,
    },
    /// Change a user's password and sign them out everywhere
    Passwd {
        name: String,
        /// Generate a random password and print it
        #[arg(long)]
        generate: bool,
    },
    /// Forgotten password: give the first administrator (or a new "admin" account) a
    /// new random password, sign it out everywhere and print the password
    ResetAdmin,
    /// Change a user's role (admin or viewer)
    Role { name: String, role: String },
    /// Sign a user out of all browsers
    Logout { name: String },
    /// Delete a user
    Delete { name: String },
}

#[derive(Subcommand)]
pub enum TokenCmd {
    /// List access tokens and TV users (TVs, apps, players, PVR clients)
    List,
    /// Create an access token (or, with --user / --login / --password, a TV user with
    /// login and password) and print it with ready-to-use URLs
    Add {
        name: String,
        /// Create a TV user (login + password, both required to sign in) instead of a token
        #[arg(long)]
        user: bool,
        /// TV user: login (tvheadend user name); default: made from the name
        #[arg(long)]
        login: Option<String>,
        /// TV user: own password (min. 8 characters); default: generated
        #[arg(long)]
        password: Option<String>,
        /// The account may not schedule recordings
        #[arg(long)]
        no_record: bool,
        /// Allowed networks/addresses/DDNS host names (comma separated; empty = anywhere)
        #[arg(long, default_value = "")]
        allow: String,
        /// Server address used in the printed URLs
        #[arg(long, default_value = "http://SERVER:9981")]
        base_url: String,
    },
    /// Set a new password (generated if none is given)
    Password {
        /// Name or login of the account
        name: String,
        password: Option<String>,
    },
    /// Enable or disable an account (name or login)
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Delete an account (name or login)
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// Print all settings (JSON) or one value
    Show { key: Option<String> },
    /// Set one value, e.g. `settings set hls_segment_seconds 4` or
    /// `settings set stream_open_cidrs '["192.168.0.0/16","myhome.ddns.net"]'`
    Set { key: String, value: String },
    /// Restore the default value of one setting
    Unset { key: String },
}

#[derive(Subcommand)]
pub enum AccessCmd {
    /// Show who may open the panel and the streams without a token
    Show,
    /// Locked out of the panel? Allow it from everywhere again (login still required)
    ResetPanel,
    /// Add a network, address or DDNS host name to the token-free stream networks
    OpenAdd { entry: String },
    /// Remove an entry from the token-free stream networks
    OpenRemove { entry: String },
}

#[derive(Subcommand)]
pub enum ChannelCmd {
    /// List channels (number, name, group, state)
    List {
        /// Also list disabled channels
        #[arg(long)]
        all: bool,
    },
    /// Print an M3U playlist (e.g. to import in a player)
    M3u {
        /// Server address used in the URLs
        #[arg(long, default_value = "http://127.0.0.1:9981")]
        base_url: String,
        /// Access token appended to the URLs
        #[arg(long, default_value = "")]
        token: String,
        /// ts (MPEG-TS, like tvheadend) or hls
        #[arg(long, default_value = "ts")]
        format: String,
    },
    /// Enable channels by number (e.g. `enable 1 2 15`)
    Enable { numbers: Vec<i64> },
    /// Disable channels by number
    Disable { numbers: Vec<i64> },
}

#[derive(Subcommand)]
pub enum DbCmd {
    /// Check the database for corruption
    Check,
    /// Compact the database file
    Vacuum,
    /// Copy the database to a file (safe while the server is running)
    Backup {
        /// Target file (default: <data-dir>/backups/simply-dvb-<date>.db)
        file: Option<PathBuf>,
    },
    /// Replace the database with a backup (stop the service first!)
    Restore { file: PathBuf },
}

fn read_password() -> Result<String> {
    if std::io::stdin().is_terminal() {
        eprint!("New password (min. 8 characters): ");
        std::io::stderr().flush().ok();
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let pw = line.trim_end_matches(['\r', '\n']).to_string();
    if pw.chars().count() < 8 {
        bail!("password must be at least 8 characters");
    }
    Ok(pw)
}

fn new_password(generate: bool) -> Result<(String, bool)> {
    if generate {
        Ok((gen_password(), true))
    } else {
        Ok((read_password()?, false))
    }
}

fn check_role(role: &str) -> Result<()> {
    if role != "admin" && role != "viewer" {
        bail!("role must be admin or viewer");
    }
    Ok(())
}

const RESTART_NOTE: &str = "A running server applies the change within a few seconds.";

/// Random password that is easy to type (no look-alike characters, no leading dash).
fn gen_password() -> String {
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut buf = [0u8; 14];
    getrandom::fill(&mut buf).expect("getrandom");
    buf.iter()
        .map(|b| A[*b as usize % A.len()] as char)
        .collect()
}

pub async fn user(db: &Db, cmd: UserCmd) -> Result<()> {
    match cmd {
        UserCmd::List => {
            println!("{:<20} {:<8} CREATED", "USER", "ROLE");
            for u in db.users().await? {
                println!(
                    "{:<20} {:<8} {}",
                    u.username,
                    u.role,
                    fmt_time(u.created_at)
                );
            }
        }
        UserCmd::Add {
            name,
            role,
            generate,
        } => {
            check_role(&role)?;
            if db.user_by_name(&name).await?.is_some() {
                bail!("user {name} already exists (use `user passwd {name}`)");
            }
            let (pw, show) = new_password(generate)?;
            db.create_user(&name, &auth::hash_password(&pw)?, &role)
                .await?;
            println!("User {name} added ({role})");
            if show {
                println!("Password: {pw}");
            }
        }
        UserCmd::Passwd { name, generate } => {
            let u = db
                .user_by_name(&name)
                .await?
                .with_context(|| format!("no user {name}"))?;
            let (pw, show) = new_password(generate)?;
            db.update_user(u.id, Some(&auth::hash_password(&pw)?), None)
                .await?;
            db.delete_user_sessions(u.id).await?;
            println!("Password changed for {name} (signed out everywhere)");
            if show {
                println!("Password: {pw}");
            }
        }
        UserCmd::ResetAdmin => {
            let pw = gen_password();
            let hash = auth::hash_password(&pw)?;
            let users = db.users().await?;
            let name = match users.iter().find(|u| u.role == "admin") {
                Some(u) => {
                    db.update_user(u.id, Some(&hash), None).await?;
                    db.delete_user_sessions(u.id).await?;
                    u.username.clone()
                }
                None => {
                    let name = if users.iter().any(|u| u.username == "admin") {
                        let u = users.iter().find(|u| u.username == "admin").unwrap();
                        db.update_user(u.id, Some(&hash), Some("admin")).await?;
                        db.delete_user_sessions(u.id).await?;
                        "admin".to_string()
                    } else {
                        db.create_user("admin", &hash, "admin").await?;
                        "admin".to_string()
                    };
                    name
                }
            };
            println!("Administrator: {name}");
            println!("Password:      {pw}");
            println!("Change it after signing in (Settings, Your account).");
        }
        UserCmd::Role { name, role } => {
            check_role(&role)?;
            let u = db
                .user_by_name(&name)
                .await?
                .with_context(|| format!("no user {name}"))?;
            if u.role == "admin" && role != "admin" {
                let admins = db
                    .users()
                    .await?
                    .iter()
                    .filter(|u| u.role == "admin")
                    .count();
                if admins <= 1 {
                    bail!("{name} is the only administrator");
                }
            }
            db.update_user(u.id, None, Some(&role)).await?;
            println!("{name} is now {role}");
        }
        UserCmd::Logout { name } => {
            let u = db
                .user_by_name(&name)
                .await?
                .with_context(|| format!("no user {name}"))?;
            let n = db.delete_user_sessions(u.id).await?;
            println!("{name} signed out ({n} session(s))");
        }
        UserCmd::Delete { name } => {
            let u = db
                .user_by_name(&name)
                .await?
                .with_context(|| format!("no user {name}"))?;
            if u.role == "admin" {
                let admins = db
                    .users()
                    .await?
                    .iter()
                    .filter(|u| u.role == "admin")
                    .count();
                if admins <= 1 {
                    bail!("{name} is the only administrator");
                }
            }
            db.delete_user(u.id).await?;
            println!("User {name} deleted");
        }
    }
    Ok(())
}

async fn token_by_name(db: &Db, name: &str) -> Result<simply_dvb::db::AccessToken> {
    db.tokens()
        .await?
        .into_iter()
        .find(|t| t.name == name || t.username.as_deref() == Some(name))
        .with_context(|| format!("no client account named {name}"))
}

pub async fn token(db: &Db, cmd: TokenCmd) -> Result<()> {
    match cmd {
        TokenCmd::List => {
            println!(
                "{:<20} {:<16} {:<8} {:<7} {:<34} {:<30} LAST USED",
                "NAME", "LOGIN", "STATE", "RECORD", "PASSWORD", "ALLOWED FROM"
            );
            for t in db.tokens().await? {
                println!(
                    "{:<20} {:<16} {:<8} {:<7} {:<34} {:<30} {}",
                    t.name,
                    t.username.as_deref().unwrap_or("-"),
                    if t.enabled { "enabled" } else { "disabled" },
                    if t.can_record { "yes" } else { "no" },
                    t.token,
                    if t.allow_cidrs.is_empty() {
                        "anywhere".to_string()
                    } else {
                        t.allow_cidrs.clone()
                    },
                    t.last_used.map(fmt_time).unwrap_or_else(|| "never".into())
                );
            }
        }
        TokenCmd::Add {
            name,
            user,
            login,
            password,
            no_record,
            allow,
            base_url,
        } => {
            simply_dvb::settings::parse_cidrs(&allow).map_err(anyhow::Error::msg)?;
            let all = db.tokens().await?;
            if all.iter().any(|t| t.name == name) {
                bail!("an account named {name} already exists");
            }
            let user = user || login.is_some() || password.is_some();
            // only a TV user has a login (made from the name when not given)
            let login = if !user {
                None
            } else {
                Some(match login {
                    Some(l) => {
                        if !simply_dvb::db::valid_login(&l) {
                            bail!("the login may contain letters, digits and - _ . @");
                        }
                        if all.iter().any(|t| {
                            t.username
                                .as_deref()
                                .is_some_and(|u| u.eq_ignore_ascii_case(&l))
                        }) {
                            bail!("the login {l} is taken");
                        }
                        l
                    }
                    None => {
                        db.free_login(&simply_dvb::db::login_from_name(&name), None)
                            .await?
                    }
                })
            };
            let token = match password {
                Some(p) if p.chars().count() < 8 => {
                    bail!("the password needs at least 8 characters")
                }
                Some(p) if all.iter().any(|t| t.token == p) => bail!("choose another password"),
                Some(p) => p,
                None => auth::random_token(24),
            };
            let kind = if user { "user" } else { "token" };
            db.create_token(&name, login.as_deref(), &token, &allow, !no_record, kind)
                .await?;
            let b = base_url.trim_end_matches('/');
            if user {
                let login = login.as_deref().unwrap_or("");
                println!("TV user {name}: login {login}, password {token}");
                println!("  tvheadend apps (HTSP, HTTP Basic): user {login}, password {token}");
            } else {
                println!("Access token {name}: {token}");
                println!("  Playlist (M3U):  {b}/playlist.m3u?token={token}");
                println!("  EPG (XMLTV):     {b}/epg.xml?token={token}");
                println!("  tvheadend apps:  any user name, the token as the password");
            }
        }
        TokenCmd::Password { name, password } => {
            let mut t = token_by_name(db, &name).await?;
            // a token is always generated; a TV user may choose its password
            let p = match password.filter(|_| t.is_user()) {
                Some(p) => p,
                None => auth::random_token(24),
            };
            if p.chars().count() < 8 {
                bail!("the password needs at least 8 characters");
            }
            if db
                .tokens()
                .await?
                .iter()
                .any(|o| o.id != t.id && o.token == p)
            {
                bail!("choose another password");
            }
            t.token = p.clone();
            db.update_token(&t).await?;
            println!(
                "{} {name}: {p}",
                if t.is_user() {
                    "New password of"
                } else {
                    "New token of"
                }
            );
        }
        TokenCmd::Enable { name } => {
            let mut t = token_by_name(db, &name).await?;
            t.enabled = true;
            db.update_token(&t).await?;
            println!("Account {name} enabled");
        }
        TokenCmd::Disable { name } => {
            let mut t = token_by_name(db, &name).await?;
            t.enabled = false;
            db.update_token(&t).await?;
            println!("Account {name} disabled");
        }
        TokenCmd::Delete { name } => {
            let t = token_by_name(db, &name).await?;
            db.delete_token(t.id).await?;
            println!("Account {name} deleted");
        }
    }
    Ok(())
}

async fn load_settings(db: &Db) -> Result<Settings> {
    Ok(match db.get_setting("config").await? {
        Some(s) => serde_json::from_str(&s).unwrap_or_default(),
        None => Settings::default(),
    })
}

async fn save_settings(db: &Db, mut s: Settings) -> Result<()> {
    s.validate().map_err(anyhow::Error::msg)?;
    db.set_setting("config", &serde_json::to_string(&s)?)
        .await?;
    Ok(())
}

pub async fn settings(db: &Db, cmd: SettingsCmd) -> Result<()> {
    let s = load_settings(db).await?;
    let mut v = serde_json::to_value(&s)?;
    match cmd {
        SettingsCmd::Show { key: None } => println!("{}", serde_json::to_string_pretty(&v)?),
        SettingsCmd::Show { key: Some(k) } => {
            let x = v.get(&k).with_context(|| format!("unknown setting {k}"))?;
            println!("{}", serde_json::to_string_pretty(x)?);
        }
        SettingsCmd::Set { key, value } => {
            let obj = v.as_object_mut().unwrap();
            let old = obj
                .get(&key)
                .with_context(|| format!("unknown setting {key} (see `settings show`)"))?
                .clone();
            // JSON where it parses (numbers, true/false, lists), text otherwise;
            // a comma separated text is accepted for lists
            let new = match serde_json::from_str::<Value>(&value) {
                Ok(x) if !(old.is_string() && !x.is_string()) => x,
                _ if old.is_array() => Value::Array(
                    value
                        .split(',')
                        .map(|x| x.trim())
                        .filter(|x| !x.is_empty())
                        .map(|x| Value::String(x.into()))
                        .collect(),
                ),
                _ => Value::String(value.clone()),
            };
            obj.insert(key.clone(), new.clone());
            let s: Settings = serde_json::from_value(v)
                .with_context(|| format!("invalid value for {key}: {value}"))?;
            save_settings(db, s).await?;
            println!("{key}: {old} -> {new}");
            println!("{RESTART_NOTE}");
        }
        SettingsCmd::Unset { key } => {
            let def = serde_json::to_value(Settings::default())?;
            let d = def
                .get(&key)
                .with_context(|| format!("unknown setting {key}"))?
                .clone();
            v.as_object_mut().unwrap().insert(key.clone(), d.clone());
            save_settings(db, serde_json::from_value(v)?).await?;
            println!("{key} reset to {d}");
            println!("{RESTART_NOTE}");
        }
    }
    Ok(())
}

pub async fn access(db: &Db, cmd: AccessCmd) -> Result<()> {
    let mut s = load_settings(db).await?;
    let list = |l: &[simply_dvb::settings::AclEntry]| {
        if l.is_empty() {
            "(none)".to_string()
        } else {
            l.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    match cmd {
        AccessCmd::Show => {
            println!(
                "Panel allowed from:         {}",
                if s.panel_allow_cidrs.is_empty() {
                    "anywhere (login required)".into()
                } else {
                    list(&s.panel_allow_cidrs)
                }
            );
            println!("Streams without a token:    {}", list(&s.stream_open_cidrs));
            println!(
                "Trusted reverse proxies:    {}",
                if s.trusted_proxies.is_empty() {
                    "(none)".to_string()
                } else {
                    s.trusted_proxies
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
            let n = db.tokens().await?.len();
            println!("Access tokens:              {n} (see `token list`)");
        }
        AccessCmd::ResetPanel => {
            s.panel_allow_cidrs.clear();
            save_settings(db, s).await?;
            println!("The panel is allowed from everywhere again (login still required).");
            println!("{RESTART_NOTE}");
        }
        AccessCmd::OpenAdd { entry } => {
            let e = simply_dvb::acl::AclEntry::parse(&entry).map_err(anyhow::Error::msg)?;
            if !s.stream_open_cidrs.contains(&e) {
                s.stream_open_cidrs.push(e);
            }
            println!("Streams without a token: {}", list(&s.stream_open_cidrs));
            save_settings(db, s).await?;
            println!("{RESTART_NOTE}");
        }
        AccessCmd::OpenRemove { entry } => {
            let e = simply_dvb::acl::AclEntry::parse(&entry).map_err(anyhow::Error::msg)?;
            let before = s.stream_open_cidrs.len();
            s.stream_open_cidrs.retain(|x| x != &e);
            if s.stream_open_cidrs.len() == before {
                bail!("{entry} is not on the list");
            }
            println!("Streams without a token: {}", list(&s.stream_open_cidrs));
            save_settings(db, s).await?;
            println!("{RESTART_NOTE}");
        }
    }
    Ok(())
}

pub async fn channel(db: &Db, cmd: ChannelCmd) -> Result<()> {
    match cmd {
        ChannelCmd::List { all } => {
            println!("{:>5}  {:<32} {:<16} STATE", "NO", "NAME", "GROUP");
            for c in db.channels().await? {
                if !all && !c.enabled {
                    continue;
                }
                println!(
                    "{:>5}  {:<32} {:<16} {}",
                    c.number,
                    c.name,
                    c.grp,
                    if !c.enabled {
                        "disabled"
                    } else if c.service_id.is_none() {
                        "no service"
                    } else {
                        "ok"
                    }
                );
            }
        }
        ChannelCmd::M3u {
            base_url,
            token,
            format,
        } => {
            if format != "ts" && format != "hls" {
                bail!("format: ts or hls");
            }
            let chans: Vec<_> = db
                .channels()
                .await?
                .into_iter()
                .filter(|c| c.enabled)
                .collect();
            let auth = if token.is_empty() {
                String::new()
            } else {
                format!("token={token}")
            };
            print!(
                "{}",
                simply_dvb::m3u::build(
                    &chans,
                    &simply_dvb::m3u::M3uOptions {
                        base: base_url.trim_end_matches('/'),
                        format: &format,
                        profile: "pass",
                        auth: &auth,
                    }
                )
            );
        }
        ChannelCmd::Enable { numbers } => set_enabled(db, &numbers, true).await?,
        ChannelCmd::Disable { numbers } => set_enabled(db, &numbers, false).await?,
    }
    Ok(())
}

async fn set_enabled(db: &Db, numbers: &[i64], on: bool) -> Result<()> {
    if numbers.is_empty() {
        bail!("give channel numbers, e.g. 1 2 15");
    }
    for mut c in db.channels().await? {
        if numbers.contains(&c.number) {
            c.enabled = on;
            db.update_channel(&c).await?;
            println!(
                "{:>5}  {} {}",
                c.number,
                c.name,
                if on { "enabled" } else { "disabled" }
            );
        }
    }
    Ok(())
}

pub async fn database(db: &Db, opts: &Options, cmd: DbCmd) -> Result<()> {
    match cmd {
        DbCmd::Check => {
            let r = db.integrity_check().await?;
            if r.len() == 1 && r[0] == "ok" {
                println!("Database OK");
            } else {
                for l in &r {
                    println!("{l}");
                }
                bail!("the database has problems – restore a backup (`db restore`)");
            }
        }
        DbCmd::Vacuum => {
            let path = opts.data_dir.join("simply-dvb.db");
            let before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            db.vacuum().await?;
            let after = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!("Database compacted: {} -> {}", mib(before), mib(after));
        }
        DbCmd::Backup { file } => {
            let file = match file {
                Some(f) => f,
                None => {
                    let dir = opts.data_dir.join("backups");
                    std::fs::create_dir_all(&dir)?;
                    dir.join(format!(
                        "simply-dvb-{}.db",
                        chrono::Local::now().format("%Y%m%d-%H%M%S")
                    ))
                }
            };
            if file.exists() {
                bail!("{} already exists", file.display());
            }
            db.backup_to(&file).await?;
            fix_ownership(&opts.data_dir, &file);
            println!(
                "Backup written: {} ({})",
                file.display(),
                mib(std::fs::metadata(&file)?.len())
            );
        }
        DbCmd::Restore { .. } => unreachable!("handled before opening the database"),
    }
    Ok(())
}

/// `db restore` runs without the database open.
pub fn restore(opts: &Options, file: &Path) -> Result<()> {
    if server_running() {
        bail!("the server is running – stop it first (systemctl stop simply-dvb)");
    }
    let head = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    if !head.starts_with(b"SQLite format 3\0") {
        bail!("{} is not an SQLite database", file.display());
    }
    let path = opts.data_dir.join("simply-dvb.db");
    if path.exists() {
        let keep = opts.data_dir.join(format!(
            "simply-dvb.db.before-restore-{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        ));
        std::fs::rename(&path, &keep)?;
        println!("Current database kept as {}", keep.display());
    }
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
    }
    std::fs::copy(file, &path)?;
    fix_ownership(&opts.data_dir, &path);
    println!("Restored {} – start the service again.", file.display());
    Ok(())
}

/// Health check: data directory, database, adapters, ports, ffmpeg.
pub async fn doctor(db: &Db, opts: &Options) -> Result<()> {
    let mut problems = 0;
    let mut line = |ok: bool, what: &str, detail: String| {
        if !ok {
            problems += 1;
        }
        println!("[{}] {what}: {detail}", if ok { " OK " } else { "FAIL" });
    };
    // data directory
    let probe = opts.data_dir.join(".write-test");
    let writable = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    line(
        writable,
        "data directory",
        opts.data_dir.display().to_string(),
    );
    // database
    let r = db.integrity_check().await?;
    line(r == ["ok"], "database", r.join("; "));
    let s = load_settings(db).await?;
    // adapters
    let adapters = simply_dvb::dvb::discover(&opts.dev_root);
    line(
        !adapters.is_empty() || !opts.virtual_dirs.is_empty(),
        "DVB adapters",
        if adapters.is_empty() {
            format!(
                "none in {} (driver/firmware loaded? `dmesg | grep -i dvb`)",
                opts.dev_root
            )
        } else {
            adapters
                .iter()
                .map(|a| format!("{} {}", a.id, a.name))
                .collect::<Vec<_>>()
                .join(", ")
        },
    );
    for a in &adapters {
        let fe = format!("{}/frontend0", a.path);
        let ok = std::fs::OpenOptions::new().read(true).open(&fe).is_ok();
        line(
            ok,
            &format!("{} access", a.id),
            if ok {
                fe
            } else {
                format!("{fe} not readable – is the user in the \"video\" group?")
            },
        );
    }
    // channels / EPG
    let chans = db.channels().await?;
    line(
        !chans.is_empty(),
        "channels",
        format!(
            "{} ({} enabled)",
            chans.len(),
            chans.iter().filter(|c| c.enabled).count()
        ),
    );
    // recordings directory
    let rec = if s.recordings_dir.is_empty() {
        opts.data_dir.join("recordings")
    } else {
        PathBuf::from(&s.recordings_dir)
    };
    let free = simply_dvb::recorder::free_space(&rec);
    line(
        free.is_none_or(|f| f > 2 << 30),
        "recordings",
        format!(
            "{} – free {}",
            rec.display(),
            free.map(gib).unwrap_or_else(|| "?".into())
        ),
    );
    // ffmpeg (optional)
    let ff = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(|l| l.to_string())
        });
    println!(
        "[{}] ffmpeg (optional, transcoding): {}",
        if ff.is_some() { " OK " } else { " -- " },
        ff.unwrap_or_else(|| "not installed – only native playback".into())
    );
    // server
    let running = server_running();
    println!(
        "[{}] server: {}",
        if running { " OK " } else { " -- " },
        if running {
            format!("listening on {}", panel_addr())
        } else {
            format!("nothing listening on {}", panel_addr())
        }
    );
    println!();
    if problems == 0 {
        println!("No problems found.");
        Ok(())
    } else {
        bail!("{problems} problem(s) found")
    }
}

/// Short overview of the installation.
pub async fn status(db: &Db, opts: &Options) -> Result<()> {
    println!("simply-dvb {}", env!("CARGO_PKG_VERSION"));
    println!("Data directory: {}", opts.data_dir.display());
    let running = server_running();
    println!(
        "Server:         {}",
        if running {
            format!("running – panel {}", panel_addr())
        } else {
            "not running".into()
        }
    );
    for (t, n) in db.table_counts().await? {
        println!("  {t:<14} {n}");
    }
    let recs = db.recordings_by_status("scheduled").await?;
    if let Some(r) = recs.iter().min_by_key(|r| r.start) {
        println!(
            "Next recording: {} – {} ({})",
            fmt_time(r.start),
            r.title,
            r.channel_name
        );
    }
    for a in simply_dvb::dvb::discover(&opts.dev_root) {
        let sys: Vec<_> = a.delivery_systems.iter().map(|d| d.label()).collect();
        println!("Adapter:        {} {} ({})", a.id, a.name, sys.join(", "));
    }
    Ok(())
}

fn panel_addr() -> String {
    let v = std::env::var("SIMPLY_DVB_LISTEN").unwrap_or_else(|_| "0.0.0.0:9980".into());
    v.split('#')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_string()
}

fn server_running() -> bool {
    let a = panel_addr();
    let port = a.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
    port.is_some_and(|p| {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], p)),
            std::time::Duration::from_millis(500),
        )
        .is_ok()
    })
}

/// When run as root (sudo), files created in the data directory get the owner of the
/// directory – otherwise the service (user simply-dvb) could no longer write them.
pub fn fix_ownership(data_dir: &Path, file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let Ok(m) = std::fs::metadata(data_dir) else {
            return;
        };
        let _ = std::os::unix::fs::chown(file, Some(m.uid()), Some(m.gid()));
    }
}

/// Database files after a command (sqlite may have created -wal/-shm as root).
pub fn fix_db_ownership(opts: &Options) {
    let base = opts.data_dir.join("simply-dvb.db");
    for ext in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{ext}", base.display()));
        if p.exists() {
            fix_ownership(&opts.data_dir, &p);
        }
    }
}

fn fmt_time(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "-".into())
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / 1048576.0)
}

fn gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / 1073741824.0)
}
